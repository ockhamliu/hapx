//! Workspace scoped-package navigation **through the real protocol** (issue
//!
//! A module that depends on a sibling module (`"@ohos/common": "file:../common"`)
//! spells that sibling's `oh-package.json5` `name` in its imports. ohpm links the
//! sibling under `oh_modules` only when it installs it, so a checked-out
//! workspace routinely has no `oh_modules/@ohos/common` at all; until the
//! workspace-package branch existed, `import { TopNavigationData } from
//! '@ohos/common'` resolved nowhere while Zed could still open the sibling's
//! files.
//!
//! This file drives the production dispatcher through an in-memory
//! `lsp_server` connection (`spawn_server_with_io`) over a hermetic temporary
//! two-module workspace, and asserts on exact protocol answers:
//!
//! * success — `textDocument/definition` on the import item **and** on a use
//!   site answers the sibling's real exported declaration, for a direct export
//!   and for both barrel shapes (`export { … } from …`, `export * from …`);
//! * control — an `oh_modules`-linked package with the same name resolves to
//!   the installed copy, not the workspace sibling (the build's copy wins);
//! * path shape — the same navigation holds when the project root contains a
//!   space, so the answer URI is percent-encoded and still decodes to the file;
//! * refresh — a `didChange` that removes the import makes the old position
//!   answer `null`, and changing the text back restores the navigation;
//! * failure — a workspace package whose entry cannot be established never
//!   fabricates a location and the session keeps answering;
//! * cleanup — every session ends with `shutdown` + `exit` returning `Ok`.
//!
//! Every fixture is materialized on disk only so the production project
//! discovery can read the manifests; the recording provider serves every source
//! read at the same paths, so the queries themselves are hermetic.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::{location_in, position_of, position_of_any};
#[cfg(unix)]
use arkts_lsp_test_support::protocol::spawn_server;
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, definition_request, did_change, expect_ok_response, initialize_request,
    initialized, receive_response, receive_result, send_did_open, shutdown_session,
    spawn_server_with_io, uri_of,
};
use lsp_server::{Connection, Message};
use lsp_types::Position;

// ------------------------------------------------------------------ fixture

/// The page an editor opens: it imports the sibling package and uses the name.
const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
/// The sibling module's declaration file, below its source root.
const DECLARATION_REL: &str = "common/src/main/ets/common/TopNavigationData.ets";
const DECLARATION: &str = "export class TopNavigationData {\n  value: number = 1;\n}\n";
const PAGE: &str = "import { TopNavigationData } from '@ohos/common';\n\
                    const item: TopNavigationData = new TopNavigationData();\n";

/// The two-module workspace profile: `common` is a module *and* a package.
const BUILD_PROFILE: &str = "{\n\
     \x20 \"modules\": [\n\
     \x20   { \"name\": \"common\", \"srcPath\": \"./common\", \"targets\": [ { \"name\": \"default\" } ] },\n\
     \x20   { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [ { \"name\": \"default\" } ] }\n\
     \x20 ]\n\
     }\n";
const COMMON_MODULE_MANIFEST: &str = "{\n\
     \x20 \"name\": \"common\",\n\
     \x20 \"type\": \"har\",\n\
     \x20 \"srcEntry\": \"./ets/pages/Index.ets\",\n\
     \x20 \"language\": \"ets\"\n\
     }\n";
const ENTRY_MODULE_MANIFEST: &str = "{\n\
     \x20 \"name\": \"entry\",\n\
     \x20 \"type\": \"entry\",\n\
     \x20 \"srcEntry\": \"./ets/pages/Index.ets\",\n\
     \x20 \"language\": \"ets\"\n\
     }\n";
const ENTRY_PACKAGE: &str = "{\n\
     \x20 \"name\": \"entry\",\n\
     \x20 \"version\": \"1.0.0\",\n\
     \x20 \"main\": \"\",\n\
     \x20 \"dependencies\": { \"@ohos/common\": \"file:../common\" }\n\
     }\n";

/// A sibling `oh-package.json5` naming `@ohos/common` with `main` as given.
fn common_package(main: &str) -> String {
    format!(
        "{{\n  \"name\": \"@ohos/common\",\n  \"version\": \"1.0.0\",\n  \"description\": \"sibling\",\n  \"main\": \"{main}\",\n  \"dependencies\": {{}}\n}}\n"
    )
}

/// The snippet in [`PAGE`] that must not be found when the entry is missing.
const USE_SITE: &str = "TopNavigationData";

// ----------------------------------- installed package with a relative barrel

/// The **real-project shape** (comment 1306): the winning copy is an
/// `oh_modules` package whose `Index.ets` is not an inline declaration but a
/// relative re-export of its own sources. The page mirrors the reported use
/// sites (`extends BaseState`, `new LoadingModel()`).
const REL_PAGE: &str = "import { BaseState, LoadingModel } from '@ohos/common';\n\
                        class Page extends BaseState {\n\
                        \x20 model: LoadingModel = new LoadingModel();\n\
                        }\n";
/// The installed package the entry module links under `oh_modules`.
#[cfg(unix)]
const INSTALLED_ROOT: &str = "entry/oh_modules/@ohos/common";
const INSTALLED_BASE_STATE_REL: &str =
    "entry/oh_modules/@ohos/common/src/main/ets/viewmodel/BaseState.ets";
const INSTALLED_BASE_STATE: &str = "export class BaseState {\n  installed: boolean = true;\n}\n";
const INSTALLED_LOADING_MODEL_REL: &str =
    "entry/oh_modules/@ohos/common/src/main/ets/model/LoadingModel.ets";
const INSTALLED_LOADING_MODEL: &str =
    "export class LoadingModel {\n  installed: boolean = true;\n}\n";

/// The workspace sibling declaring the same names: the installed copy must win,
/// so an answer naming these files would be the wrong copy.
const SIBLING_BASE_STATE_REL: &str = "common/src/main/ets/viewmodel/BaseState.ets";
const SIBLING_BASE_STATE: &str = "export class BaseState {\n  sibling: boolean = true;\n}\n";
const SIBLING_LOADING_MODEL_REL: &str = "common/src/main/ets/model/LoadingModel.ets";
const SIBLING_LOADING_MODEL: &str = "export class LoadingModel {\n  sibling: boolean = true;\n}\n";

/// Both barrels re-export the installed copies relatively, one named and one
/// starred, so the two supported shapes are exercised on the same fixture.
const NAMED_BARREL: &str = "export { BaseState } from './src/main/ets/viewmodel/BaseState';\n\
                            export { LoadingModel } from './src/main/ets/model/LoadingModel';\n";
const STAR_BARREL: &str = "export * from './src/main/ets/viewmodel/BaseState';\n\
                           export * from './src/main/ets/model/LoadingModel';\n";

/// A two-module workspace whose entry module links an `oh_modules` copy of
/// `@ohos/common` whose entry `Index.ets` is `barrel`. The sibling module
/// declares the same classes, so every answer proves *which* copy won.
fn installed_relative_barrel(barrel: &str) -> Workspace {
    Workspace::new("workspace")
        .skeleton(common_package("Index.ets"))
        .file(
            "common/Index.ets",
            "export * from './src/main/ets/viewmodel/BaseState';\n\
             export * from './src/main/ets/model/LoadingModel';\n",
        )
        .file(SIBLING_BASE_STATE_REL, SIBLING_BASE_STATE)
        .file(SIBLING_LOADING_MODEL_REL, SIBLING_LOADING_MODEL)
        .file(
            "entry/oh_modules/@ohos/common/oh-package.json5",
            &common_package("Index.ets"),
        )
        .file("entry/oh_modules/@ohos/common/Index.ets", barrel)
        .file(INSTALLED_BASE_STATE_REL, INSTALLED_BASE_STATE)
        .file(INSTALLED_LOADING_MODEL_REL, INSTALLED_LOADING_MODEL)
}

/// A hermetic project tree on disk **and** the same table published into a
/// recording provider at the materialized root.
struct Workspace {
    _temp: tempfile::TempDir,
    root: PathBuf,
    sdk_root: PathBuf,
    cache_root: PathBuf,
    files: Vec<(PathBuf, String)>,
}

impl Workspace {
    /// An empty workspace whose project directory is named `dir`.
    fn new(dir: &str) -> Workspace {
        let temp = tempfile::TempDir::new().expect("create a temporary workspace");
        let root = temp.path().join(dir);
        let sdk_root = temp.path().join("sdk");
        let cache_root = temp.path().join("cache");
        for directory in [&root, &sdk_root, &cache_root] {
            std::fs::create_dir_all(directory).expect("create the workspace layout");
        }
        Workspace {
            _temp: temp,
            root,
            sdk_root,
            cache_root,
            files: Vec::new(),
        }
    }

    /// Write `text` at `rel` and remember it for the provider.
    fn file(mut self, rel: &str, text: &str) -> Workspace {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the file's parent");
        }
        std::fs::write(&path, text).expect("write the fixture file");
        self.files.push((PathBuf::from(rel), text.to_string()));
        self
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// The project's `build-profile.json5`, module manifests and page.
    fn skeleton(self, common_package: String) -> Workspace {
        self.file("build-profile.json5", BUILD_PROFILE)
            .file("common/src/main/module.json5", COMMON_MODULE_MANIFEST)
            .file("entry/src/main/module.json5", ENTRY_MODULE_MANIFEST)
            .file("common/oh-package.json5", &common_package)
            .file("entry/oh-package.json5", ENTRY_PACKAGE)
            .file(PAGE_REL, PAGE)
    }

    /// The same table the fixture wrote to disk, published into a recording
    /// provider at the materialized root.
    fn io(&self) -> Arc<MemLoaderIo> {
        let io = Arc::new(MemLoaderIo::new());
        for (rel, text) in &self.files {
            io.add_file(self.root.join(rel), text.clone());
        }
        io
    }
}

// ------------------------------------------------------------------ harness

/// One in-memory server session over a materialized workspace and its recording
/// provider.
struct Harness {
    connection: Connection,
    handle: JoinHandle<anyhow::Result<()>>,
    workspace: Workspace,
}

impl Harness {
    fn start(workspace: Workspace) -> Harness {
        let io = workspace.io();
        let config = ServerConfig::new(
            workspace.root.clone(),
            workspace.sdk_root.clone(),
            workspace.cache_root.clone(),
        );
        let (connection, handle) = spawn_server_with_io(config, io);
        Harness {
            connection,
            handle,
            workspace,
        }
    }

    /// The same session over the **real filesystem**: the production
    /// `FsLoaderIo` reads the materialized fixture, so a real directory symlink
    /// (the ohpm install shape) is followed by the provider while the resolver
    /// keeps the lexical link path. The `#[cfg(unix)]` cases use this.
    #[cfg(unix)]
    fn start_on_disk(workspace: Workspace) -> Harness {
        let config = ServerConfig::new(
            workspace.root.clone(),
            workspace.sdk_root.clone(),
            workspace.cache_root.clone(),
        );
        let (connection, handle) = spawn_server(config);
        Harness {
            connection,
            handle,
            workspace,
        }
    }

    /// `initialize` → capabilities, then `initialized`. The preload runs before
    /// the initialize response, so the workspace manifests are already frozen.
    fn handshake(&self) {
        self.connection
            .sender
            .send(initialize_request(&self.workspace.root))
            .expect("send initialize");
        let response = receive_response(&self.connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize answers capabilities: {:?}",
            response.response_result
        );
        self.connection
            .sender
            .send(initialized())
            .expect("send initialized");
    }

    fn open(&self, rel: &str, text: &str) {
        send_did_open(&self.connection, &self.workspace.path(rel), text);
    }

    /// Replace the whole open page at `version`.
    fn replace(&self, rel: &str, version: i32, text: &str) {
        let uri = path_to_uri(&self.workspace.path(rel));
        let change = lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        };
        self.connection
            .sender
            .send(did_change(&uri, version, vec![change]))
            .expect("send didChange");
    }

    fn answer(&self, request: Message, id: i32) -> serde_json::Value {
        self.connection.sender.send(request).expect("send request");
        receive_result(&self.connection, id)
    }

    fn definition(&self, id: i32, rel: &str, position: Position) -> serde_json::Value {
        self.answer(
            definition_request(id, &path_to_uri(&self.workspace.path(rel)), position),
            id,
        )
    }

    fn shutdown(self) -> anyhow::Result<()> {
        shutdown_session(&self.connection);
        self.handle
            .join()
            .expect("the server thread does not panic")
    }
}

// ------------------------------------------------------------------- success

/// A **direct export**: the sibling's `main` names the declaration file itself.
fn direct_export_workspace() -> Workspace {
    Workspace::new("workspace")
        .skeleton(common_package(
            "./src/main/ets/common/TopNavigationData.ets",
        ))
        .file(DECLARATION_REL, DECLARATION)
}

/// The import item and a use site both answer the sibling's declaration, and the
/// answer is never the importing page.
#[test]
fn a_workspace_sibling_import_navigates_to_its_exported_declaration() {
    let harness = Harness::start(direct_export_workspace());
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let expected = location_in(
        uri_of(&harness.workspace.path(DECLARATION_REL)).as_str(),
        DECLARATION,
        "TopNavigationData",
        0,
    );
    for (id, occurrence) in [(2, 0), (3, 1), (4, 2)] {
        let value = harness.definition(id, PAGE_REL, position_of_any(PAGE, USE_SITE, occurrence));
        let location = one_definition_location(&value);
        assert_eq!(
            location, expected,
            "workspace package occurrence {occurrence} must land on the declaration"
        );
        assert_ne!(
            location.uri,
            uri_of(&harness.workspace.path(PAGE_REL)),
            "the answer is never the importing page"
        );
    }

    assert!(harness.shutdown().is_ok());
}

/// A **module-root barrel** with a named re-export (`export { … } from …`)
/// answers the declaration at the import item and the local import binding at
/// a use site.
#[test]
fn a_named_barrel_module_root_entry_forwards_to_the_declaration() {
    let harness = Harness::start(
        Workspace::new("workspace")
            .skeleton(common_package("Index.ets"))
            .file(
                "common/Index.ets",
                "export { TopNavigationData } from './src/main/ets/common/TopNavigationData';\n",
            )
            .file(DECLARATION_REL, DECLARATION),
    );
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let declaration = location_in(
        uri_of(&harness.workspace.path(DECLARATION_REL)).as_str(),
        DECLARATION,
        "TopNavigationData",
        0,
    );
    let binding = location_in(
        uri_of(&harness.workspace.path(PAGE_REL)).as_str(),
        PAGE,
        USE_SITE,
        0,
    );
    for (id, occurrence, expected) in [(2, 0, declaration), (3, 1, binding)] {
        assert_eq!(
            one_definition_location(&harness.definition(
                id,
                PAGE_REL,
                position_of_any(PAGE, USE_SITE, occurrence),
            )),
            expected,
            "the named barrel must forward occurrence {occurrence} to the declaration"
        );
    }

    assert!(harness.shutdown().is_ok());
}

/// The **star barrel** shape (`export * from …`) answers the same two targets.
#[test]
fn a_star_barrel_module_root_entry_forwards_to_the_declaration() {
    let harness = Harness::start(
        Workspace::new("workspace")
            .skeleton(common_package("Index.ets"))
            .file(
                "common/Index.ets",
                "export * from './src/main/ets/common/TopNavigationData';\n",
            )
            .file(DECLARATION_REL, DECLARATION),
    );
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let declaration = location_in(
        uri_of(&harness.workspace.path(DECLARATION_REL)).as_str(),
        DECLARATION,
        "TopNavigationData",
        0,
    );
    let binding = location_in(
        uri_of(&harness.workspace.path(PAGE_REL)).as_str(),
        PAGE,
        USE_SITE,
        0,
    );
    for (id, occurrence, expected) in [(2, 0, declaration), (3, 1, binding)] {
        assert_eq!(
            one_definition_location(&harness.definition(
                id,
                PAGE_REL,
                position_of_any(PAGE, USE_SITE, occurrence),
            )),
            expected,
            "the star barrel must forward occurrence {occurrence} to the declaration"
        );
    }

    assert!(harness.shutdown().is_ok());
}

// ------------------------------------------------------------------- control

/// An **`oh_modules`-linked** package with the same name resolves to the
/// installed copy, not the workspace sibling: that is the copy the build reads.
#[test]
fn an_installed_scoped_package_wins_over_the_workspace_sibling() {
    let installed_declaration =
        "export class TopNavigationData {\n  from: string = 'installed';\n}\n";
    let harness = Harness::start(
        Workspace::new("workspace")
            .skeleton(common_package(
                "./src/main/ets/common/TopNavigationData.ets",
            ))
            .file(DECLARATION_REL, DECLARATION)
            // The installed copy, linked by ohpm under the entry module. Its
            // entry declares the name itself (the shape the existing
            // `oh_modules` coverage pins), so this test isolates *priority*:
            // installed beats the workspace sibling.
            .file(
                "entry/oh_modules/@ohos/common/oh-package.json5",
                &common_package("index.ets"),
            )
            .file(
                "entry/oh_modules/@ohos/common/index.ets",
                installed_declaration,
            ),
    );
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let expected = location_in(
        uri_of(
            &harness
                .workspace
                .path("entry/oh_modules/@ohos/common/index.ets"),
        )
        .as_str(),
        installed_declaration,
        "TopNavigationData",
        0,
    );
    for (id, occurrence) in [(2, 0), (3, 1)] {
        assert_eq!(
            one_definition_location(&harness.definition(
                id,
                PAGE_REL,
                position_of_any(PAGE, USE_SITE, occurrence),
            )),
            expected,
            "the installed package must win over the workspace sibling"
        );
    }

    assert!(harness.shutdown().is_ok());
}

// ----------------------------------- installed package with a relative barrel

/// The real-project shape (comment 1306): the winning `oh_modules` copy's entry
/// is a **relative** named barrel. The import token and both use sites land on
/// the installed declaration — never the workspace sibling, never the page.
#[test]
fn an_installed_relative_named_barrel_forwards_to_the_installed_declaration() {
    let harness = Harness::start(installed_relative_barrel(NAMED_BARREL));
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let base_state = location_in(
        uri_of(&harness.workspace.path(INSTALLED_BASE_STATE_REL)).as_str(),
        INSTALLED_BASE_STATE,
        "BaseState",
        0,
    );
    let loading_model = location_in(
        uri_of(&harness.workspace.path(INSTALLED_LOADING_MODEL_REL)).as_str(),
        INSTALLED_LOADING_MODEL,
        "LoadingModel",
        0,
    );
    for (id, occurrence) in [(2, 0), (3, 1)] {
        let location = one_definition_location(&harness.definition(
            id,
            PAGE_REL,
            position_of_any(REL_PAGE, "BaseState", occurrence),
        ));
        assert_eq!(
            location, base_state,
            "the named barrel must forward BaseState occurrence {occurrence}"
        );
        assert_ne!(
            location.uri,
            uri_of(&harness.workspace.path(SIBLING_BASE_STATE_REL)),
            "the installed copy wins, not the workspace sibling"
        );
    }
    for (id, occurrence) in [(4, 0), (5, 1), (6, 2)] {
        let location = one_definition_location(&harness.definition(
            id,
            PAGE_REL,
            position_of_any(REL_PAGE, "LoadingModel", occurrence),
        ));
        assert_eq!(
            location, loading_model,
            "the named barrel must forward LoadingModel occurrence {occurrence}"
        );
        assert_ne!(
            location.uri,
            uri_of(&harness.workspace.path(SIBLING_LOADING_MODEL_REL)),
            "the installed copy wins, not the workspace sibling"
        );
    }
    assert_ne!(
        base_state.uri,
        uri_of(&harness.workspace.path(PAGE_REL)),
        "the answer is never the importing page"
    );

    assert!(harness.shutdown().is_ok());
}

/// The same shape through `export *`: every constituent is still forwarded.
#[test]
fn an_installed_relative_star_barrel_forwards_to_the_installed_declaration() {
    let harness = Harness::start(installed_relative_barrel(STAR_BARREL));
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let expected = [
        (
            "BaseState",
            INSTALLED_BASE_STATE_REL,
            INSTALLED_BASE_STATE,
            SIBLING_BASE_STATE_REL,
            &[0usize, 1][..],
        ),
        (
            "LoadingModel",
            INSTALLED_LOADING_MODEL_REL,
            INSTALLED_LOADING_MODEL,
            SIBLING_LOADING_MODEL_REL,
            &[0usize, 1, 2][..],
        ),
    ];
    let mut id = 2;
    for (name, installed_rel, installed_text, sibling_rel, occurrences) in expected {
        for &occurrence in occurrences {
            let location = one_definition_location(&harness.definition(
                id,
                PAGE_REL,
                position_of_any(REL_PAGE, name, occurrence),
            ));
            assert_eq!(
                location,
                location_in(
                    uri_of(&harness.workspace.path(installed_rel)).as_str(),
                    installed_text,
                    name,
                    0,
                ),
                "the star barrel must forward {name} occurrence {occurrence}"
            );
            assert_ne!(
                location.uri,
                uri_of(&harness.workspace.path(sibling_rel)),
                "the installed copy wins for {name}"
            );
            id += 1;
        }
    }

    assert!(harness.shutdown().is_ok());
}

/// A relative re-export whose `..` leaves the installed package root is
/// rejected: it must not resolve through the workspace sibling. The barrel's
/// second, in-package export still resolves, which is what proves the ladder
/// works on this fixture and only the escape is refused.
#[test]
fn a_relative_reexport_that_escapes_the_installed_package_fails_honestly() {
    let harness = Harness::start(installed_relative_barrel(
        "export { BaseState } from '../../../../common/src/main/ets/viewmodel/BaseState';\n\
         export { LoadingModel } from './src/main/ets/model/LoadingModel';\n",
    ));
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let page_uri = uri_of(&harness.workspace.path(PAGE_REL));
    let sibling_uri = uri_of(&harness.workspace.path(SIBLING_BASE_STATE_REL));
    let installed_uri = uri_of(&harness.workspace.path(INSTALLED_BASE_STATE_REL));
    for (id, occurrence) in [(2, 0), (3, 1)] {
        let value = harness.definition(
            id,
            PAGE_REL,
            position_of_any(REL_PAGE, "BaseState", occurrence),
        );
        if value.is_null() {
            continue;
        }
        for location in definition_locations(&value) {
            assert_ne!(
                location.uri, sibling_uri,
                "a `..` escape must not resolve the workspace sibling"
            );
            assert_ne!(
                location.uri, installed_uri,
                "a rejected escape must not fabricate the declaration"
            );
            assert_eq!(
                location.uri, page_uri,
                "the only location the server may name is the in-file binding"
            );
        }
    }
    // The same entry's legal relative export still resolves: the fix is not
    // simply refusing every relative re-export inside the package.
    assert_eq!(
        one_definition_location(&harness.definition(
            4,
            PAGE_REL,
            position_of_any(REL_PAGE, "LoadingModel", 2),
        )),
        location_in(
            uri_of(&harness.workspace.path(INSTALLED_LOADING_MODEL_REL)).as_str(),
            INSTALLED_LOADING_MODEL,
            "LoadingModel",
            0,
        ),
        "an in-package relative export still resolves"
    );

    assert!(harness.shutdown().is_ok());
}

/// A relative re-export naming a file that does not exist in the installed
/// package is an honest absence: no location, no panic, session alive.
#[test]
fn a_relative_reexport_to_a_missing_target_fails_honestly() {
    let harness = Harness::start(installed_relative_barrel(
        "export { BaseState } from './src/main/ets/viewmodel/Missing';\n\
         export { LoadingModel } from './src/main/ets/model/LoadingModel';\n",
    ));
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let page_uri = uri_of(&harness.workspace.path(PAGE_REL));
    let installed_uri = uri_of(&harness.workspace.path(INSTALLED_BASE_STATE_REL));
    for (id, occurrence) in [(2, 0), (3, 1)] {
        let value = harness.definition(
            id,
            PAGE_REL,
            position_of_any(REL_PAGE, "BaseState", occurrence),
        );
        if value.is_null() {
            continue;
        }
        for location in definition_locations(&value) {
            assert_ne!(
                location.uri, installed_uri,
                "a missing relative target must not answer the declaration"
            );
            assert_eq!(
                location.uri, page_uri,
                "the in-file binding is the only honest location"
            );
        }
    }
    // The session keeps serving: the same page's other import still resolves.
    assert_eq!(
        one_definition_location(&harness.definition(
            4,
            PAGE_REL,
            position_of_any(REL_PAGE, "LoadingModel", 2),
        )),
        location_in(
            uri_of(&harness.workspace.path(INSTALLED_LOADING_MODEL_REL)).as_str(),
            INSTALLED_LOADING_MODEL,
            "LoadingModel",
            0,
        ),
        "the missing BaseState re-export did not end the session's useful answers"
    );

    assert!(harness.shutdown().is_ok());
}

/// A `didChange` that drops the import refreshes the installed-relative answer
/// to `null`, and changing the text back restores it: no stale target lingers.
#[test]
fn a_change_that_removes_the_installed_relative_import_refreshes_the_answer() {
    let harness = Harness::start(installed_relative_barrel(NAMED_BARREL));
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let use_site = position_of_any(REL_PAGE, "BaseState", 1);
    let expected = location_in(
        uri_of(&harness.workspace.path(INSTALLED_BASE_STATE_REL)).as_str(),
        INSTALLED_BASE_STATE,
        "BaseState",
        0,
    );
    assert_eq!(
        one_definition_location(&harness.definition(2, PAGE_REL, use_site)),
        expected
    );

    harness.replace(PAGE_REL, 2, "class Page { value: number = 0; }\n");
    assert!(
        harness.definition(3, PAGE_REL, use_site).is_null(),
        "the refreshed answer is null, not the stale installed declaration"
    );

    harness.replace(PAGE_REL, 3, REL_PAGE);
    assert_eq!(
        one_definition_location(&harness.definition(4, PAGE_REL, use_site)),
        expected,
        "the answer follows the client text back"
    );

    assert!(harness.shutdown().is_ok());
}

/// Unix-only: the real `ohpm` install shape, a **directory symlink**
/// `entry/oh_modules/@ohos/common -> ../../../common`. The production
/// `FsLoaderIo` follows the link when it reads, while the answer URI keeps the
/// lexical link path (openable, and distinct from the real sibling path).
#[cfg(unix)]
#[test]
fn a_real_oh_modules_symlink_forwards_through_the_lexical_uri() {
    let workspace = Workspace::new("workspace")
        .skeleton(common_package("Index.ets"))
        .file("common/Index.ets", STAR_BARREL)
        .file(SIBLING_BASE_STATE_REL, INSTALLED_BASE_STATE)
        .file(SIBLING_LOADING_MODEL_REL, INSTALLED_LOADING_MODEL);
    let link = workspace.path(INSTALLED_ROOT);
    std::fs::create_dir_all(link.parent().expect("the link's parent")).expect("create oh_modules");
    std::os::unix::fs::symlink("../../../common", &link)
        .expect("link the sibling under oh_modules");

    let harness = Harness::start_on_disk(workspace);
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let expected = location_in(
        uri_of(&harness.workspace.path(INSTALLED_BASE_STATE_REL)).as_str(),
        INSTALLED_BASE_STATE,
        "BaseState",
        0,
    );
    for (id, occurrence) in [(2, 0), (3, 1)] {
        let location = one_definition_location(&harness.definition(
            id,
            PAGE_REL,
            position_of_any(REL_PAGE, "BaseState", occurrence),
        ));
        assert_eq!(
            location, expected,
            "the symlinked copy forwards occurrence {occurrence}"
        );
        assert_ne!(
            location.uri,
            uri_of(&harness.workspace.path(SIBLING_BASE_STATE_REL)),
            "the answer keeps the lexical oh_modules spelling, not the real path"
        );
    }

    assert!(harness.shutdown().is_ok());
}

/// Unix-only: a **dangling symlink** named by the installed package's relative
/// re-export is an honest absence — nothing is fabricated and the session never
/// panics. The barrel's other, real export still resolves, so the ladder is
/// proven to work on this fixture.
#[cfg(unix)]
#[test]
fn a_dangling_package_relative_target_fails_honestly() {
    let workspace = Workspace::new("workspace")
        .skeleton(common_package("Index.ets"))
        .file("common/Index.ets", STAR_BARREL)
        .file(SIBLING_BASE_STATE_REL, INSTALLED_BASE_STATE)
        .file(SIBLING_LOADING_MODEL_REL, INSTALLED_LOADING_MODEL)
        .file(
            "entry/oh_modules/@ohos/common/oh-package.json5",
            &common_package("Index.ets"),
        )
        .file(
            "entry/oh_modules/@ohos/common/Index.ets",
            "export { BaseState } from './src/main/ets/viewmodel/Dangling';\n\
             export { LoadingModel } from './src/main/ets/model/LoadingModel';\n",
        )
        .file(INSTALLED_LOADING_MODEL_REL, INSTALLED_LOADING_MODEL);
    let dangling =
        workspace.path("entry/oh_modules/@ohos/common/src/main/ets/viewmodel/Dangling.ets");
    std::fs::create_dir_all(dangling.parent().expect("the link's parent"))
        .expect("create the viewmodel directory");
    std::os::unix::fs::symlink("Missing.ets", &dangling).expect("dangling target link");

    let harness = Harness::start_on_disk(workspace);
    harness.handshake();
    harness.open(PAGE_REL, REL_PAGE);

    let page_uri = uri_of(&harness.workspace.path(PAGE_REL));
    let installed_uri = uri_of(&harness.workspace.path(INSTALLED_BASE_STATE_REL));
    for (id, occurrence) in [(2, 0), (3, 1)] {
        let value = harness.definition(
            id,
            PAGE_REL,
            position_of_any(REL_PAGE, "BaseState", occurrence),
        );
        if value.is_null() {
            continue;
        }
        for location in definition_locations(&value) {
            assert_ne!(
                location.uri, installed_uri,
                "a dangling relative target must not fabricate the declaration"
            );
            assert_eq!(
                location.uri, page_uri,
                "the in-file binding is the only honest location"
            );
        }
    }
    // The same barrel's real export still resolves through the real provider.
    assert_eq!(
        one_definition_location(&harness.definition(
            4,
            PAGE_REL,
            position_of_any(REL_PAGE, "LoadingModel", 2),
        )),
        location_in(
            uri_of(&harness.workspace.path(INSTALLED_LOADING_MODEL_REL)).as_str(),
            INSTALLED_LOADING_MODEL,
            "LoadingModel",
            0,
        ),
        "the real relative export beside the dangling one still resolves"
    );

    assert!(harness.shutdown().is_ok());
}

// ---------------------------------------------------------------- path shape

/// The same workspace-sibling navigation holds when the project root contains a
/// space: the answer URI is percent-encoded and still decodes to the file.
#[test]
fn a_project_root_with_a_space_still_navigates_to_the_sibling_declaration() {
    let harness = Harness::start(
        Workspace::new("work space")
            .skeleton(common_package("Index.ets"))
            .file(
                "common/Index.ets",
                "export * from './src/main/ets/common/TopNavigationData';\n",
            )
            .file(DECLARATION_REL, DECLARATION),
    );
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let declaration = uri_of(&harness.workspace.path(DECLARATION_REL));
    assert!(
        declaration.as_str().contains("%20"),
        "the spaced root must be percent-encoded in the URI: {}",
        declaration.as_str()
    );
    let expected = location_in(
        uri_of(&harness.workspace.path(PAGE_REL)).as_str(),
        PAGE,
        USE_SITE,
        0,
    );
    assert_eq!(
        one_definition_location(&harness.definition(
            2,
            PAGE_REL,
            position_of_any(PAGE, USE_SITE, 1),
        )),
        expected,
        "a barrel use site answers its local binding with the spaced root's URI"
    );

    assert!(harness.shutdown().is_ok());
}

// ------------------------------------------------------------------- refresh

/// The answer follows the client text: removing the import makes the old
/// position answer `null`, and changing the text back restores the navigation —
/// so a stale snapshot cannot keep serving the old target.
#[test]
fn a_change_that_removes_the_import_refreshes_the_workspace_answer() {
    let harness = Harness::start(direct_export_workspace());
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let use_site = position_of_any(PAGE, USE_SITE, 1);
    let expected = location_in(
        uri_of(&harness.workspace.path(DECLARATION_REL)).as_str(),
        DECLARATION,
        "TopNavigationData",
        0,
    );
    assert_eq!(
        one_definition_location(&harness.definition(2, PAGE_REL, use_site)),
        expected
    );

    harness.replace(PAGE_REL, 2, "const item = 0;\n");
    assert!(
        harness.definition(3, PAGE_REL, use_site).is_null(),
        "the refreshed answer is null, not the stale declaration"
    );

    harness.replace(PAGE_REL, 3, PAGE);
    assert_eq!(
        one_definition_location(&harness.definition(4, PAGE_REL, use_site)),
        expected,
        "the answer follows the client text back"
    );

    assert!(harness.shutdown().is_ok());
}

// ------------------------------------------------------------------- failure

/// A workspace package whose `main` names no existing file and which has no
/// barrel never fabricates a location, and the session keeps answering.
#[test]
fn a_workspace_package_with_no_entry_never_fabricates_a_location() {
    let harness =
        Harness::start(Workspace::new("workspace").skeleton(common_package("Missing.ets")));
    harness.handshake();
    harness.open(PAGE_REL, PAGE);

    let page_uri = uri_of(&harness.workspace.path(PAGE_REL));
    let declaration_uri = uri_of(&harness.workspace.path(DECLARATION_REL));
    for (id, occurrence) in [(2, 0), (3, 1)] {
        let value = harness.definition(id, PAGE_REL, position_of_any(PAGE, USE_SITE, occurrence));
        if value.is_null() {
            continue;
        }
        let locations = definition_locations(&value);
        assert!(!locations.is_empty(), "a null-or-location answer: {value}");
        for location in &locations {
            assert_ne!(
                location.uri, declaration_uri,
                "an absent entry must not answer the missing declaration"
            );
            assert_eq!(
                location.uri, page_uri,
                "the only location the server may name is the in-file binding"
            );
        }
    }

    // The session keeps serving: a plain same-file name still resolves.
    assert_eq!(
        one_definition_location(&harness.definition(4, PAGE_REL, position_of(PAGE, "item", 0),)),
        location_in(page_uri.as_str(), PAGE, "item", 0),
        "the failure did not end the session's useful answers"
    );

    assert!(harness.shutdown().is_ok());
}

/// A location answer as a flat list, whatever scalar/array shape was chosen.
fn definition_locations(value: &serde_json::Value) -> Vec<lsp_types::Location> {
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("a definition result: {error}: {value}"));
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        other => panic!("expected locations, got {other:?}"),
    }
}

/// The single location a definition answer carries; panics on `null` or a
/// multi-location answer (this file's queries all name one declaration).
fn one_definition_location(value: &serde_json::Value) -> lsp_types::Location {
    let mut locations = definition_locations(value);
    assert_eq!(locations.len(), 1, "exactly one location: {value}");
    locations.pop().expect("one location")
}

/// The capabilities answer advertises `textDocument/definition`, so the request
/// every test above drives is one the client was told about.
#[test]
fn initialize_advertises_definition_for_a_workspace() {
    let harness = Harness::start(direct_export_workspace());
    harness
        .connection
        .sender
        .send(initialize_request(&harness.workspace.root))
        .expect("send initialize");
    let (_, result) = expect_ok_response(
        Message::Response(receive_response(&harness.connection, INITIALIZE_ID)),
        INITIALIZE_ID,
    );
    let result: lsp_types::InitializeResult =
        serde_json::from_value(result).expect("an initialize result");
    assert!(
        result.capabilities.definition_provider.is_some(),
        "definition is advertised: {:?}",
        result.capabilities
    );
    harness
        .connection
        .sender
        .send(initialized())
        .expect("send initialized");
    assert!(harness.shutdown().is_ok());
}
