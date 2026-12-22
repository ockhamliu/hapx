//! Protocol tests for `workspace/willRenameFiles`.
//!
//! The fixture project is copied into a fresh tempdir for every session, the
//! edits are asserted on the JSON the server actually sent, applied to the
//! files, the files are renamed, and a new session re-resolves the import at
//! its new path. The checks cover:
//!
//! * static relative imports and re-exports (named, star, type-only);
//! * a renamed target, a moved importer, and several renames in one request;
//! * extension and index elision, including an entry that loses its index name
//!   and the suffix changing from `.ets` to `.ts`;
//! * an unsaved overlay as the text and range source, with the applied edit
//!   re-resolved through a watched-file batch in the same session;
//! * targets the file table does not know, and directory/file requests that
//!   need no edit, answering null;
//! * capability negotiation: the static `workspace.fileOperations.willRename`
//!   filter is advertised only when the client opted in, while the request is
//!   served either way.
//!
//! The in-memory connection drives the same `run_connection` loop the stdio
//! session uses; the shared `hapx lsp-host` is a separate technical-preview
//! surface and does not serve file operations.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::text::{path_to_uri, uri_to_path};
use arkts_lsp_test_support::answers::{apply_edits, rename_edits, touched_uris};
use arkts_lsp_test_support::coords::{offset_of_any, position_at, position_of_any};
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::protocol::{
    await_preload, definition_request, did_change, did_open, initialize_request_with_capabilities,
    initialized, notify, receive_response, request,
};
use lsp_server::Connection;
use lsp_types::{
    ClientCapabilities, DidChangeWatchedFilesParams, FileChangeType, FileEvent, FileRename,
    GotoDefinitionResponse, RenameFilesParams, WorkspaceClientCapabilities, WorkspaceEdit,
    WorkspaceFileOperationsClientCapabilities,
};
use serde_json::{Value, json};

// ----------------------------------------------------------------- fixture

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/file-rename/project")
}

const INDEX: &str = "entry/src/main/ets/pages/Index.ets";
const MOVED: &str = "entry/src/main/ets/pages/Moved.ets";
const TYPED: &str = "entry/src/main/ets/pages/Typed.ets";
const HELPERS_INDEX: &str = "entry/src/main/ets/pages/helpers/index.ets";
const UTIL: &str = "entry/src/main/ets/common/Util.ets";
const CORE: &str = "entry/src/main/ets/common/Core.ets";
const COMMON_INDEX: &str = "entry/src/main/ets/common/index.ets";
const BARREL: &str = "entry/src/main/ets/common/Barrel.ets";
const TYPES: &str = "entry/src/main/ets/common/Types.ts";

/// One live in-memory session over a private copy of the fixture.
struct Session {
    _temp: tempfile::TempDir,
    root: PathBuf,
    connection: Connection,
    handle: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Session {
    fn start(capabilities: ClientCapabilities) -> (Session, Value) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        copy_dir(&fixture_project(), &root);
        Session::start_on(temp, root, capabilities)
    }

    fn start_existing(root: PathBuf, temp: tempfile::TempDir) -> Session {
        Session::start_on(temp, root, ClientCapabilities::default()).0
    }

    fn start_on(
        temp: tempfile::TempDir,
        root: PathBuf,
        capabilities: ClientCapabilities,
    ) -> (Session, Value) {
        let config = ServerConfig::new(
            root.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, connection) = Connection::memory();
        let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
        connection
            .sender
            .send(initialize_request_with_capabilities(&root, capabilities))
            .expect("send initialize");
        let response = receive_response(&connection, 1);
        let result = response.response_result.expect("initialize succeeds");
        connection
            .sender
            .send(initialized())
            .expect("send initialized");
        let session = Session {
            _temp: temp,
            root,
            connection,
            handle: Some(handle),
        };
        let _ = await_preload(&session.connection);
        (session, result)
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn uri(&self, relative: &str) -> String {
        path_to_uri(&self.path(relative))
    }

    fn text(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).expect("fixture text")
    }

    fn will_rename(&self, id: i32, renames: &[(&str, &str)]) -> Value {
        self.connection
            .sender
            .send(request(
                id,
                "workspace/willRenameFiles",
                RenameFilesParams {
                    files: renames
                        .iter()
                        .map(|(old, new)| FileRename {
                            old_uri: self.uri(old),
                            new_uri: self.uri(new),
                        })
                        .collect(),
                },
            ))
            .expect("send willRenameFiles");
        receive_response(&self.connection, id)
            .response_result
            .expect("willRenameFiles succeeds")
    }

    fn definition(&self, id: i32, relative: &str, source: &str, needle: &str) -> Value {
        let position = position_of_any(source, needle, 0);
        self.connection
            .sender
            .send(definition_request(id, &self.uri(relative), position))
            .expect("send definition");
        receive_response(&self.connection, id)
            .response_result
            .expect("definition succeeds")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let _ = self
            .connection
            .sender
            .send(request(999, "shutdown", Value::Null));
        let _ = receive_response(&self.connection, 999);
        let _ = self.connection.sender.send(notify("exit", Value::Null));
        let _ = handle.join();
    }
}

fn parse_edit(value: &Value) -> Option<WorkspaceEdit> {
    (!value.is_null()).then(|| serde_json::from_value(value.clone()).expect("a WorkspaceEdit"))
}

/// The content range (quotes excluded) of the `occurrence`-th `quoted`
/// specifier literal in `source`.
fn content_range(source: &str, quoted: &str, occurrence: usize) -> lsp_types::Range {
    let start = offset_of_any(source, quoted, occurrence) + 1;
    let end = start + quoted.len() - 2;
    lsp_types::Range {
        start: position_at(source, start),
        end: position_at(source, end),
    }
}

fn pair(
    source: &str,
    quoted: &str,
    occurrence: usize,
    new_text: &str,
) -> (lsp_types::Range, String) {
    (
        content_range(source, quoted, occurrence),
        new_text.to_string(),
    )
}

fn assert_edits(edit: &WorkspaceEdit, uri: &str, expected: &[(lsp_types::Range, String)]) {
    assert_eq!(
        rename_edits(edit, uri),
        expected.to_vec(),
        "the edits of {uri}"
    );
}

/// Apply every edit of `edit` to the file it names, from disk.
fn apply_edit_on_disk(edit: &WorkspaceEdit) {
    for uri in touched_uris(edit) {
        let path = uri_to_path(&uri).expect("a file URI");
        let source = std::fs::read_to_string(&path).expect("the edited file exists");
        let pairs = rename_edits(edit, &uri);
        let updated = apply_edits(&source, &pairs);
        std::fs::write(&path, updated).expect("write the applied edit");
    }
}

fn rename_on_disk(root: &Path, old: &str, new: &str) {
    let old = root.join(old);
    let new = root.join(new);
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent).expect("create the rename target directory");
    }
    std::fs::rename(&old, &new).expect("rename the fixture file");
}

fn definition_uris(value: &Value) -> Vec<String> {
    if value.is_null() {
        return Vec::new();
    }
    let response: GotoDefinitionResponse =
        serde_json::from_value(value.clone()).expect("a definition response");
    match response {
        GotoDefinitionResponse::Scalar(location) => vec![location.uri.as_str().to_string()],
        GotoDefinitionResponse::Array(locations) => locations
            .iter()
            .map(|l| l.uri.as_str().to_string())
            .collect(),
        GotoDefinitionResponse::Link(links) => links
            .iter()
            .map(|l| l.target_uri.as_str().to_string())
            .collect(),
    }
}

fn client_with_file_operations(will_rename: bool) -> ClientCapabilities {
    ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            file_operations: Some(WorkspaceFileOperationsClientCapabilities {
                will_rename: Some(will_rename),
                ..WorkspaceFileOperationsClientCapabilities::default()
            }),
            ..WorkspaceClientCapabilities::default()
        }),
        ..ClientCapabilities::default()
    }
}

// -------------------------------------------------------------- negotiation

#[test]
fn negotiation_advertises_static_will_rename_only_after_client_opt_in() {
    let (session, quiet) = Session::start(ClientCapabilities::default());
    assert!(
        quiet["capabilities"]["workspace"]
            .get("fileOperations")
            .is_none(),
        "a client that did not opt into file operations is not advertised the filter: {quiet}"
    );

    let (opted_in, result) = Session::start(client_with_file_operations(true));
    let file_operations = &result["capabilities"]["workspace"]["fileOperations"];
    let filters = file_operations["willRename"]["filters"]
        .as_array()
        .expect("the static willRename filter");
    assert_eq!(filters.len(), 1);
    assert_eq!(filters[0]["scheme"], json!("file"));
    assert_eq!(filters[0]["pattern"]["glob"], json!("**/*.{ets,ts,js}"));
    assert_eq!(filters[0]["pattern"]["matches"], json!("file"));
    assert!(
        file_operations["willRename"].get("didCreate").is_none()
            && file_operations.get("didCreate").is_none()
            && file_operations.get("didRename").is_none()
            && file_operations.get("didDelete").is_none()
            && file_operations.get("willCreate").is_none()
            && file_operations.get("willDelete").is_none()
            && file_operations.get("willRename").is_some(),
        "only the one implemented file operation is advertised: {file_operations}"
    );
    drop(opted_in);

    let (explicitly_no, result) = Session::start(client_with_file_operations(false));
    assert!(
        result["capabilities"]["workspace"]
            .get("fileOperations")
            .is_none(),
        "an explicit willRename:false does not open the gate"
    );
    drop(explicitly_no);
    drop(session);
}

#[test]
fn the_request_is_served_without_the_client_opt_in() {
    // The handler is not gated on the client's opt-in: a direct request with
    // default client capabilities is answered.
    let (session, result) = Session::start(ClientCapabilities::default());
    assert!(
        result["capabilities"]["workspace"]
            .get("fileOperations")
            .is_none()
    );
    let value = session.will_rename(10, &[(UTIL, CORE)]);
    let edit = parse_edit(&value).expect("a default-capability client still gets the edit");
    assert_eq!(
        touched_uris(&edit).len(),
        3,
        "the same three importers as with the opt-in"
    );
}

// ------------------------------------------------- static imports / exports

#[test]
fn renaming_an_import_target_rewrites_static_imports_and_re_exports() {
    let (session, _) = Session::start(ClientCapabilities::default());
    let value = session.will_rename(10, &[(UTIL, CORE)]);
    let edit = parse_edit(&value).expect("the rename has an edit");

    let index = session.text(INDEX);
    let barrel = session.text(BARREL);
    let moved = session.text(MOVED);
    assert_eq!(
        touched_uris(&edit),
        vec![session.uri(BARREL), session.uri(INDEX), session.uri(MOVED),]
    );
    assert_edits(
        &edit,
        &session.uri(INDEX),
        &[
            pair(&index, "'../common/Util'", 0, "../common/Core"),
            pair(&index, "'../common/Util.ets'", 0, "../common/Core.ets"),
            pair(&index, "'../common/Util'", 1, "../common/Core"),
        ],
    );
    assert_edits(
        &edit,
        &session.uri(BARREL),
        &[
            pair(&barrel, "'./Util'", 0, "./Core"),
            pair(&barrel, "'./Util'", 1, "./Core"),
        ],
    );
    assert_edits(
        &edit,
        &session.uri(MOVED),
        &[pair(&moved, "'../common/Util'", 0, "../common/Core")],
    );
    assert!(
        rename_edits(&edit, &session.uri(TYPED)).is_empty(),
        "an unrelated file is not touched"
    );

    // Apply the WorkspaceEdit and rename the file, then re-resolve from the
    // renamed path in a fresh session.
    apply_edit_on_disk(&edit);
    rename_on_disk(&session.root, UTIL, CORE);
    let root = session.root.clone();
    // Keep `session` alive for its tempdir; the fresh session reads the same
    // renamed project.
    let fresh = Session::start_existing(root.clone(), tempfile::tempdir().unwrap());
    let index = std::fs::read_to_string(root.join(INDEX)).expect("the edited Index");
    let defined = fresh.definition(20, INDEX, &index, "helper()");
    let uris = definition_uris(&defined);
    assert!(
        uris.iter().any(|uri| uri.ends_with("/common/Core.ets")),
        "the applied specifier re-resolves to the renamed file: {defined}"
    );
    assert!(
        uris.iter().all(|uri| !uri.ends_with("/common/Util.ets")),
        "nothing still resolves to the old file: {uris:?}"
    );
}

#[test]
fn a_type_only_import_in_a_ts_file_is_rewritten_too() {
    let (session, _) = Session::start(ClientCapabilities::default());
    let value = session.will_rename(10, &[(TYPES, "entry/src/main/ets/common/Identifiers.ts")]);
    let edit = parse_edit(&value).expect("the type-only import has an edit");
    let typed = session.text(TYPED);
    assert_eq!(touched_uris(&edit), vec![session.uri(TYPED)]);
    assert_edits(
        &edit,
        &session.uri(TYPED),
        &[pair(
            &typed,
            "'../common/Types'",
            0,
            "../common/Identifiers",
        )],
    );
}

#[test]
fn changing_the_source_suffix_keeps_extension_elision() {
    let (session, _) = Session::start(ClientCapabilities::default());
    let value = session.will_rename(10, &[(UTIL, "entry/src/main/ets/common/Util.ts")]);
    let edit = parse_edit(&value).expect("the rename has an edit");
    let index = session.text(INDEX);

    // `../common/Util` still finds Util.ts by suffix elision, so only the
    // explicitly-suffixed clause changes its extension. The re-export and the
    // other importers keep their elided spelling untouched.
    assert_eq!(touched_uris(&edit), vec![session.uri(INDEX)]);
    assert_edits(
        &edit,
        &session.uri(INDEX),
        &[pair(&index, "'../common/Util.ets'", 0, "../common/Util.ts")],
    );

    apply_edit_on_disk(&edit);
    rename_on_disk(&session.root, UTIL, "entry/src/main/ets/common/Util.ts");
    let root = session.root.clone();
    let fresh = Session::start_existing(root.clone(), tempfile::tempdir().unwrap());
    let index = std::fs::read_to_string(root.join(INDEX)).expect("the edited Index");
    let defined = fresh.definition(20, INDEX, &index, "explicit()");
    assert!(
        definition_uris(&defined)
            .iter()
            .any(|uri| uri.ends_with("/common/Util.ts")),
        "the explicit extension and the elided clauses both resolve to Util.ts: {defined}"
    );
}

// -------------------------------------------- moved importers / multi-file

#[test]
fn moved_importers_and_multiple_file_renames_compose_in_one_request() {
    let (session, _) = Session::start(ClientCapabilities::default());
    let value = session.will_rename(
        10,
        &[
            (MOVED, "entry/src/main/ets/pages/deep/Moved.ets"),
            (UTIL, CORE),
            (HELPERS_INDEX, "entry/src/main/ets/pages/helpers/tools.ets"),
        ],
    );
    let edit = parse_edit(&value).expect("the multi-file rename has an edit");
    let index = session.text(INDEX);
    let barrel = session.text(BARREL);
    let moved = session.text(MOVED);
    assert_eq!(
        touched_uris(&edit),
        vec![session.uri(BARREL), session.uri(INDEX), session.uri(MOVED),],
        "the edit to a moved importer is keyed by its old URI, the document the \
         client applies it to before the rename"
    );
    assert_edits(
        &edit,
        &session.uri(INDEX),
        &[
            pair(&index, "'../common/Util'", 0, "../common/Core"),
            pair(&index, "'../common/Util.ets'", 0, "../common/Core.ets"),
            pair(&index, "'./helpers'", 0, "./helpers/tools"),
            pair(&index, "'../common/Util'", 1, "../common/Core"),
        ],
    );
    assert_edits(
        &edit,
        &session.uri(BARREL),
        &[
            pair(&barrel, "'./Util'", 0, "./Core"),
            pair(&barrel, "'./Util'", 1, "./Core"),
        ],
    );
    assert_edits(
        &edit,
        &session.uri(MOVED),
        &[
            pair(&moved, "'../common/Util'", 0, "../../common/Core"),
            pair(&moved, "'./helpers'", 0, "../helpers/tools"),
        ],
    );

    apply_edit_on_disk(&edit);
    rename_on_disk(
        &session.root,
        MOVED,
        "entry/src/main/ets/pages/deep/Moved.ets",
    );
    rename_on_disk(&session.root, UTIL, CORE);
    rename_on_disk(
        &session.root,
        HELPERS_INDEX,
        "entry/src/main/ets/pages/helpers/tools.ets",
    );
    let root = session.root.clone();
    let fresh = Session::start_existing(root.clone(), tempfile::tempdir().unwrap());
    let moved = std::fs::read_to_string(root.join("entry/src/main/ets/pages/deep/Moved.ets"))
        .expect("the moved, edited importer");
    let helper = fresh.definition(
        20,
        "entry/src/main/ets/pages/deep/Moved.ets",
        &moved,
        "helper()",
    );
    assert!(
        definition_uris(&helper)
            .iter()
            .any(|uri| uri.ends_with("/common/Core.ets")),
        "the moved importer resolves the renamed target from its new directory: {helper}"
    );
    let local = fresh.definition(
        21,
        "entry/src/main/ets/pages/deep/Moved.ets",
        &moved,
        "local()",
    );
    assert!(
        definition_uris(&local)
            .iter()
            .any(|uri| uri.ends_with("/pages/helpers/tools.ets")),
        "the moved importer resolves the index entry under its new name: {local}"
    );
    let index = std::fs::read_to_string(root.join(INDEX)).expect("the edited Index");
    let local = fresh.definition(22, INDEX, &index, "local()");
    assert!(
        definition_uris(&local)
            .iter()
            .any(|uri| uri.ends_with("/pages/helpers/tools.ets")),
        "the unchanged importer's re-spelled index entry resolves: {local}"
    );
}

// ------------------------------------------ extension / index elision

#[test]
fn an_index_entry_keeps_its_directory_spelling_until_it_loses_the_index_name() {
    let (session, _) = Session::start(ClientCapabilities::default());
    let value = session.will_rename(
        10,
        &[(COMMON_INDEX, "entry/src/main/ets/common/shared/index.ets")],
    );
    let edit = parse_edit(&value).expect("the index rename has an edit");
    let index = session.text(INDEX);
    assert_eq!(touched_uris(&edit), vec![session.uri(INDEX)]);
    assert_edits(
        &edit,
        &session.uri(INDEX),
        &[pair(&index, "'../common'", 0, "../common/shared")],
    );

    apply_edit_on_disk(&edit);
    rename_on_disk(
        &session.root,
        COMMON_INDEX,
        "entry/src/main/ets/common/shared/index.ets",
    );
    let root = session.root.clone();
    let fresh = Session::start_existing(root.clone(), tempfile::tempdir().unwrap());
    let index = std::fs::read_to_string(root.join(INDEX)).expect("the edited Index");
    let shared = fresh.definition(20, INDEX, &index, "shared()");
    assert!(
        definition_uris(&shared)
            .iter()
            .any(|uri| uri.ends_with("/common/shared/index.ets")),
        "the directory spelling resolves the moved index entry: {shared}"
    );

    let value = fresh.will_rename(
        21,
        &[(
            "entry/src/main/ets/common/shared/index.ets",
            "entry/src/main/ets/common/shared/core.ets",
        )],
    );
    let edit = parse_edit(&value).expect("the second index rename has an edit");
    assert_edits(
        &edit,
        &fresh.uri(INDEX),
        &[pair(
            &index,
            "'../common/shared'",
            0,
            "../common/shared/core",
        )],
    );
}

// ----------------------------------------------------------- unsaved overlay

const OVERLAY: &str = "// unsaved overlay\n\
import { helper } from '../common/Util';\n\
import { helper as explicit } from '../common/Util.ets';\n\
import { shared } from '../common';\n\
import { local } from './helpers';\n\
import { helper as again } from '../common/Util';\n\
export { helper as exported } from '../common/Util';\n\
\n\
export function useAll(): number {\n\
  return helper() + explicit() + shared() + local() + again();\n\
}\n";

#[test]
fn an_unsaved_overlay_is_the_text_and_range_source_and_re_resolves_in_session() {
    let (session, _) = Session::start(ClientCapabilities::default());
    let index_uri = session.uri(INDEX);
    session
        .connection
        .sender
        .send(did_open(&index_uri, 1, OVERLAY))
        .expect("open the overlay");

    let value = session.will_rename(10, &[(UTIL, CORE)]);
    let edit = parse_edit(&value).expect("the overlay import has an edit");
    assert_eq!(
        touched_uris(&edit),
        vec![session.uri(BARREL), index_uri.clone(), session.uri(MOVED)]
    );
    // The overlay shifts every line by one and adds a sixth import: the ranges
    // and the extra `again` clause come from the unsaved text, not the disk
    // file.
    assert_edits(
        &edit,
        &index_uri,
        &[
            pair(OVERLAY, "'../common/Util'", 0, "../common/Core"),
            pair(OVERLAY, "'../common/Util.ets'", 0, "../common/Core.ets"),
            pair(OVERLAY, "'../common/Util'", 1, "../common/Core"),
            pair(OVERLAY, "'../common/Util'", 2, "../common/Core"),
        ],
    );
    let updated = apply_edits(OVERLAY, &rename_edits(&edit, &index_uri));
    assert!(updated.contains("import { helper as again } from '../common/Core';"));

    // Apply the disk-side edits and the rename, then report the overlay change
    // and a watched-file batch. The next request is the barrier that applies
    // the batch before it answers.
    apply_edit_on_disk(&edit);
    // `apply_edit_on_disk` also wrote Index.ets on disk; that file is open, so
    // its overlay stays the authority. Restore the disk copy to its original
    // text so the test proves the overlay, not the disk edit, is used.
    std::fs::write(
        session.path(INDEX),
        std::fs::read_to_string(fixture_project().join(INDEX)).expect("fixture Index"),
    )
    .expect("restore the on-disk Index");
    rename_on_disk(&session.root, UTIL, CORE);

    session
        .connection
        .sender
        .send(did_change(
            &index_uri,
            2,
            vec![lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: updated.clone(),
            }],
        ))
        .expect("send the overlay change");
    session
        .connection
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            DidChangeWatchedFilesParams {
                changes: vec![
                    FileEvent {
                        uri: session.uri(BARREL).parse().expect("uri"),
                        typ: FileChangeType::CHANGED,
                    },
                    FileEvent {
                        uri: session.uri(MOVED).parse().expect("uri"),
                        typ: FileChangeType::CHANGED,
                    },
                    FileEvent {
                        uri: session.uri(UTIL).parse().expect("uri"),
                        typ: FileChangeType::DELETED,
                    },
                    FileEvent {
                        uri: session.uri(CORE).parse().expect("uri"),
                        typ: FileChangeType::CREATED,
                    },
                ],
            },
        ))
        .expect("send the watched-file batch");

    let defined = session.definition(20, INDEX, &updated, "again()");
    assert!(
        definition_uris(&defined)
            .iter()
            .any(|uri| uri.ends_with("/common/Core.ets")),
        "the applied overlay import re-resolves through the watched rename: {defined}"
    );
}

// ------------------------------------------------------------ unknown targets

#[test]
fn an_unknown_target_or_a_directory_rename_answers_null() {
    let (session, _) = Session::start(ClientCapabilities::default());
    assert!(
        session
            .will_rename(
                10,
                &[(
                    "entry/src/main/ets/common/Missing.ets",
                    "entry/src/main/ets/common/Other.ets",
                )]
            )
            .is_null(),
        "a target the file table does not know has nothing to rewrite"
    );
    // `pages/Broken.ets` spells an import of `../common/Ghost`, but Ghost does
    // not exist and the resolver does not select it: the unknown target is not
    // matched lexically and no edit is invented for the unresolved clause.
    assert!(
        session
            .will_rename(
                15,
                &[(
                    "entry/src/main/ets/common/Ghost.ets",
                    "entry/src/main/ets/common/Other.ets",
                )]
            )
            .is_null(),
        "an unresolved relative clause is not guessed into an edit by spelling"
    );
    assert!(
        session
            .will_rename(
                11,
                &[
                    ("entry/src/main/ets/pages", "entry/src/main/ets/views"),
                    ("notes.txt", "renamed.txt"),
                ]
            )
            .is_null(),
        "a directory rename and a non-source file carry no relative import edit"
    );
    assert!(
        session.will_rename(12, &[(UTIL, UTIL)]).is_null(),
        "a no-op rename has no edit"
    );
    // The same old target is unknown once a rename has happened.
    let value = session.will_rename(13, &[(UTIL, CORE)]);
    assert!(parse_edit(&value).is_some(), "the real rename has an edit");
    apply_edit_on_disk(&parse_edit(&value).unwrap());
    rename_on_disk(&session.root, UTIL, CORE);
    session
        .connection
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            DidChangeWatchedFilesParams {
                changes: vec![
                    FileEvent {
                        uri: session.uri(UTIL).parse().expect("uri"),
                        typ: FileChangeType::DELETED,
                    },
                    FileEvent {
                        uri: session.uri(CORE).parse().expect("uri"),
                        typ: FileChangeType::CREATED,
                    },
                ],
            },
        ))
        .expect("send the watched rename");
    assert!(
        session.will_rename(14, &[(UTIL, CORE)]).is_null(),
        "after the rename the old path is no longer a target any import resolves to"
    );
}

#[test]
fn malformed_params_are_an_invalid_params_error() {
    let (session, _) = Session::start(ClientCapabilities::default());
    session
        .connection
        .sender
        .send(request(
            10,
            "workspace/willRenameFiles",
            json!({"files": "not-an-array"}),
        ))
        .expect("send malformed params");
    let response = receive_response(&session.connection, 10);
    let error = response
        .response_result
        .expect_err("malformed params are refused");
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::InvalidParams as i32,
        "{error:?}"
    );
}
