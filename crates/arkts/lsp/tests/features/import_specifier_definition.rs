//! Definition on an `import`/`export … from` **module specifier**.
//!
//! The SDK's own `Context.d.ts` opens with seven relative imports
//! (`./EventHub`, `../bundleManager/ApplicationInfo`, `./ApplicationContext`,
//! `../@ohos.base`, `./BaseContext`, `../@ohos.resourceManager`,
//! `../@ohos.app.ability.contextConstant`), and go-to-definition inside one of
//! those path strings used to answer nothing: the shared anchor reads a string
//! token only as a **string key** (`b['run']`, which requires brackets and a
//! receiver), so a module path was refused by construction. These tests pin the
//! definition-only reader that answers it, and the boundary it must not cross.
//!
//! # The fixture
//!
//! A hermetic `SdkFixture` under **virtual roots that contain a space**
//! (`/arkts fixture/…`), published into a recording
//! [`MemLoaderIo`](arkts_lsp::base_db::MemLoaderIo): every byte an analysis
//! request reads is the provider's, so the "definition reads nothing"
//! measurement is real rather than assumed, and the percent-encoded URI a real
//! toolchain path produces (`…/arkts%20fixture/…`) is exercised by every test
//! here. `Context.d.ts` mirrors the SDK's import block plus the clause shapes
//! the issue asks for: a side-effect import and both static re-export forms.
//!
//! The project model is built by hand (the `crossfile_navigation` convention),
//! so there is no manifest discovery and the whole fixture is the two roots the
//! recording provider publishes.
//!
//! # What each test covers
//!
//! * success — all seven SDK paths, the side-effect import, `export { X } from`
//!   and `export * from`, and a project file's own relative import; each answers
//!   the target module's complete top-level source span;
//! * references on a specifier — every
//!   import/re-export specifier edge and every established dynamic import that
//!   resolves to the same target module, projected onto the specifier's
//!   **content** span (quotes excluded), in both `includeDeclaration` contexts;
//!   a plain string, an unresolvable specifier and a same-named symbol stay
//!   independent, and `rename` keeps refusing a module path;
//! * boundary — every caret position inside the quotes answers the same
//!   location while a caret past the closing quote does not; import **names**
//!   (default, named, `type`-only) keep answering the exported declaration; an
//!   open target, a closed target, a completed project table and a closed
//!   declaration all answer the same;
//! * failure — a missing file, a specifier refused by the SDK containment rule
//!   (with the escaping target published first, so the refusal is containment
//!   and not absence), and a target no input published (a spent load budget):
//!   each answers nothing rather than a same-named symbol;
//! * cleanup/freshness — an ordinary string is never a module specifier, the
//!   definition query performs **zero** provider reads, and a materialized SDK
//!   declaration's bytes and mtime are unchanged by the queries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::references::{ReferencesGate, cold_gate, references};
use arkts_lsp::features::rename::prepare_rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, position_of_any, range_of};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;

// ---------------------------------------------------------------- fixture

/// The virtual project root: a space in the path, so every URI here is
/// percent-encoded the way a real `<toolchains>/api-26.0.0.105-ide-…` path is.
const PROJECT_ROOT: &str = "/arkts fixture/project";
/// The virtual SDK root (the directory *containing* `openharmony`).
const SDK_ROOT: &str = "/arkts fixture/sdk";
/// The SDK's declaration directory.
const API_REL: &str = "openharmony/ets/api";
/// The declaration under test, at the real SDK's relative location.
const CONTEXT_REL: &str = "openharmony/ets/api/application/Context.d.ts";
/// A project page, so the project half of the fixture has a source file.
const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
/// A project module the page can import relatively.
const UTIL_REL: &str = "entry/src/main/ets/pages/util.ts";
/// A file the fixture publishes **outside** both the project root and the SDK
/// trees: the target the containment refusal is about.
const OUTSIDE_REL: &str = "outside/util.ts";
/// The relative specifier an SDK declaration would need to reach
/// [`OUTSIDE_REL`]: five `..` climb from `api/application` to the root the
/// project and the SDK share.
const ESCAPING_SPECIFIER: &str = "../../../../../outside/util";

const PAGE: &str = "import { util } from './util';\nconst kept = util;\n";
const UTIL: &str = "export const util = 1;\n";
const OUTSIDE: &str = "export const outside = 1;\n";

/// The SDK target files, so a test can read a declaration's own text without a
/// second copy of it.
const SDK_FILES: &[(&str, &str)] = &[
    (
        "application/EventHub.d.ts",
        "export declare class EventHub {}\n",
    ),
    (
        "bundleManager/ApplicationInfo.d.ts",
        "export default class ApplicationInfo {}\n",
    ),
    (
        "application/ApplicationContext.d.ts",
        "export declare interface ApplicationContext {}\n",
    ),
    (
        "application/BaseContext.d.ts",
        "export declare class BaseContext {}\n",
    ),
    (
        "@ohos.base.d.ts",
        "export declare type AsyncCallback<T> = (err: T) => void;\n",
    ),
    (
        "@ohos.resourceManager.d.ts",
        "export declare const resourceManager: number;\n",
    ),
    (
        "@ohos.app.ability.contextConstant.d.ts",
        "export declare const contextConstant: number;\n",
    ),
    (
        "application/sideEffect.d.ts",
        "export declare const sideEffect: number;\n",
    ),
    (
        "application/Reexported.d.ts",
        "export declare const Reexported: number;\n",
    ),
    (
        "application/Starred.d.ts",
        "export declare const Starred: number;\n",
    ),
];

/// The SDK declaration's import block: the issue's seven paths, a side-effect
/// import, and both static re-export shapes.
const CONTEXT: &str = "\
import { EventHub } from './EventHub';
import ApplicationInfo from '../bundleManager/ApplicationInfo';
import type { ApplicationContext } from './ApplicationContext';
import { BaseContext } from './BaseContext';
import { AsyncCallback } from '../@ohos.base';
import { resourceManager } from '../@ohos.resourceManager';
import { contextConstant } from '../@ohos.app.ability.contextConstant';
import './sideEffect';
export { Reexported } from './Reexported';
export * from './Starred';

export declare class Context extends BaseContext {
  readonly eventHub: EventHub;
}
";

/// The seven relative specifiers of the issue, each with its target file.
const SDK_IMPORTS: &[(&str, &str)] = &[
    ("./EventHub", "application/EventHub.d.ts"),
    (
        "../bundleManager/ApplicationInfo",
        "bundleManager/ApplicationInfo.d.ts",
    ),
    (
        "./ApplicationContext",
        "application/ApplicationContext.d.ts",
    ),
    ("./BaseContext", "application/BaseContext.d.ts"),
    ("../@ohos.base", "@ohos.base.d.ts"),
    ("../@ohos.resourceManager", "@ohos.resourceManager.d.ts"),
    (
        "../@ohos.app.ability.contextConstant",
        "@ohos.app.ability.contextConstant.d.ts",
    ),
];

/// The side-effect import and the two re-export shapes, each with its file.
const SDK_CLAUSES: &[(&str, &str)] = &[
    ("./sideEffect", "application/sideEffect.d.ts"),
    ("./Reexported", "application/Reexported.d.ts"),
    ("./Starred", "application/Starred.d.ts"),
];

/// The text of one SDK target file.
fn sdk_text(rel: &str) -> &'static str {
    SDK_FILES
        .iter()
        .find(|(name, _)| *name == rel)
        .map(|(_, text)| *text)
        .expect("the target is part of the fixture")
}

/// The fixture every test starts from: the SDK declaration and every file it
/// imports, plus a project page and the module it imports.
fn fixture() -> SdkFixture {
    let mut fixture = SdkFixture::new()
        .with_roots(PROJECT_ROOT, SDK_ROOT)
        .project_file(PAGE_REL, PAGE)
        .project_file(UTIL_REL, UTIL)
        .sdk_file(CONTEXT_REL, CONTEXT);
    for (rel, text) in SDK_FILES {
        fixture = fixture.sdk_file(format!("{API_REL}/{rel}"), *text);
    }
    fixture
}

/// One hermetic session: the host over the recording provider, and the provider
/// itself so a test can count reads and publish extra files.
struct Session {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
}

impl Session {
    fn new() -> Session {
        Session::with_budget(None)
    }

    fn with_budget(budget: Option<LoadBudget>) -> Session {
        let fixture = fixture();
        let io = fixture.mem_io();
        let project_root = fixture.project_root().to_path_buf();
        let module_root = project_root.join("entry/src/main/ets");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: project_root.clone(),
            workspace_uri: path_to_uri(&project_root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: module_root.clone(),
                source_root: module_root,
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "import-specifier".to_string(),
        });
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            fixture.sdk_root().to_path_buf(),
        ));
        let host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        Session {
            host: match budget {
                Some(budget) => host.with_load_budget(budget),
                None => host,
            },
            io,
        }
    }

    /// Open `path` (whose text the caller gives) and answer its URI.
    fn open(&mut self, path: &Path, text: &str) -> String {
        let uri = path_to_uri(path);
        self.host
            .open_document(Document::from_path(uri.clone(), path, 1, text));
        uri
    }

    /// The SDK declaration's absolute path.
    fn context_path(&self) -> PathBuf {
        Path::new(SDK_ROOT).join(CONTEXT_REL)
    }

    /// The absolute path of an SDK-relative file.
    fn sdk_path(&self, rel: &str) -> PathBuf {
        Path::new(SDK_ROOT).join(API_REL).join(rel)
    }

    /// Open the SDK declaration and answer its URI.
    fn open_context(&mut self) -> String {
        let path = self.context_path();
        self.open(&path, CONTEXT)
    }
}

// ---------------------------------------------------------------- helpers

/// A position one character into the content of the string spelling
/// `specifier`: inside the quotes, on the path's first character.
fn inside(text: &str, specifier: &str) -> lsp_types::Position {
    let quoted = format!("'{specifier}'");
    let at = position_of_any(text, &quoted, 0);
    lsp_types::Position {
        line: at.line,
        character: at.character + 1,
    }
}

/// The location a target **module** answers: its complete source span.
fn module_location(path: &Path, text: &str) -> lsp_types::Location {
    let document = Document::new(path_to_uri(path), 1, text);
    let end = document.line_index().position(
        text,
        u32::try_from(text.len())
            .expect("the fixture text fits the crate's u32 position range")
            .into(),
    );
    lsp_types::Location {
        uri: path_to_uri(path).parse().expect("a valid URI"),
        range: lsp_types::Range {
            start: lsp_types::Position::default(),
            end,
        },
    }
}

/// The module span whose start is the first occurrence of `first`.
fn module_location_from(path: &Path, text: &str, first: &str) -> lsp_types::Location {
    let document = Document::new(path_to_uri(path), 1, text);
    let end = document.line_index().position(
        text,
        u32::try_from(text.len())
            .expect("the fixture text fits the crate's u32 position range")
            .into(),
    );
    let start = range_of(text, first, 0).start;
    lsp_types::Location {
        uri: path_to_uri(path).parse().expect("a valid URI"),
        range: lsp_types::Range { start, end },
    }
}

/// The location of the whole-word `needle` inside `uri`'s own text.
///
/// Not the harness's `location_in`: the harness's builds a location from a URI
/// and a range in one text, while the answers here are read out of a *second*
/// file the fixture ships, so the declaring file's own text is the one the
/// range is measured in.
fn declaration_at(uri: &str, text: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("a valid URI"),
        range: range_of(text, needle, occurrence),
    }
}

// ---------------------------------------------------------------- success

/// Every relative path of the issue's declaration answers its complete target
/// module and nothing else, with the target never opened.
#[test]
fn every_context_import_path_answers_its_target_file() {
    let mut session = Session::new();
    let uri = session.open_context();
    let snapshot = session.host.snapshot();

    for &(specifier, target) in SDK_IMPORTS {
        assert_eq!(
            definitions(&snapshot, &uri, inside(CONTEXT, specifier)),
            vec![module_location(&session.sdk_path(target), sdk_text(target))],
            "the caret in {specifier:?} names {target}"
        );
    }
}

/// The clause shapes beyond a plain named import — a side-effect import (which
/// binds no name at all), a named re-export and a star re-export — are recorded
/// by the item tree as clauses with a specifier span, so the reader answers
/// them without recognising any clause shape itself.
#[test]
fn side_effect_imports_and_static_re_exports_answer_their_targets() {
    let mut session = Session::new();
    let uri = session.open_context();
    let snapshot = session.host.snapshot();

    for &(specifier, target) in SDK_CLAUSES {
        assert_eq!(
            definitions(&snapshot, &uri, inside(CONTEXT, specifier)),
            vec![module_location(&session.sdk_path(target), sdk_text(target))],
            "the caret in {specifier:?} names {target}"
        );
    }
}

/// A project file's own relative import is the same question — the resolver
/// selects the target and the answer is its file location — so the reader is
/// not SDK-specific.
#[test]
fn a_project_files_relative_import_answers_its_target() {
    let mut session = Session::new();
    let page = Path::new(PROJECT_ROOT).join(PAGE_REL);
    let uri = session.open(&page, PAGE);
    session.host.preload_project();
    let snapshot = session.host.snapshot();

    assert_eq!(
        definitions(&snapshot, &uri, inside(PAGE, "./util")),
        vec![module_location(
            &Path::new(PROJECT_ROOT).join(UTIL_REL),
            UTIL
        )],
    );
}

/// A dynamic-import literal and a static clause use the same complete module
/// target span.
#[test]
fn dynamic_import_specifier_answers_the_complete_module_target() {
    let (mut session, _page) = reverse_edge_session();
    let lazy = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Lazy.ets");
    let lazy_uri = session.open(&lazy, LAZY_IMPORTER);
    let snapshot = session.host.snapshot();

    assert_eq!(
        definitions(&snapshot, &lazy_uri, inside(LAZY_IMPORTER, "./util"),),
        vec![module_location(
            &Path::new(PROJECT_ROOT).join(UTIL_REL),
            UTIL,
        )],
    );
}

const IMPORT_TARGET_LEAF: &str = "\
/* header */

export default class Main {}
export const pair = 1;
";
const IMPORT_TARGET_BARREL: &str = "\
export { default } from './leaf';
export { pair as renamed } from './leaf';
export * as api from './leaf';
";
const IMPORT_TARGET_TOP: &str = "\
export { default } from './barrel';
export { renamed as forwarded } from './barrel';
export { api as bucket } from './barrel';
";
const IMPORT_TARGET_PAGE: &str = "\
import Main from './top';
import { forwarded as local } from './top';
import * as all from './leaf';
import { bucket } from './top';
export const used = [Main, local, all, bucket];
";

/// Direct, default, named, aliased, namespace, named re-export and namespace
/// barrel spellings all use the same target rule: symbols land on their origin
/// declaration and modules land on their complete source span.
#[test]
fn import_shapes_and_multi_hop_barrels_share_one_target_rule() {
    let mut session = Session::new();
    let leaf = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/leaf.ts");
    let barrel = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/barrel.ts");
    let top = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/top.ts");
    let page = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Imports.ets");
    session.io.add_file(&leaf, IMPORT_TARGET_LEAF);
    session.io.add_file(&barrel, IMPORT_TARGET_BARREL);
    session.io.add_file(&top, IMPORT_TARGET_TOP);
    session.io.add_file(&page, IMPORT_TARGET_PAGE);
    session.host.preload_project();
    let leaf_uri = session.open(&leaf, IMPORT_TARGET_LEAF);
    let barrel_uri = session.open(&barrel, IMPORT_TARGET_BARREL);
    let top_uri = session.open(&top, IMPORT_TARGET_TOP);
    let page_uri = session.open(&page, IMPORT_TARGET_PAGE);
    let snapshot = session.host.snapshot();
    let leaf_module = module_location_from(&leaf, IMPORT_TARGET_LEAF, "export default");

    assert_eq!(
        definitions(
            &snapshot,
            &page_uri,
            position_of(IMPORT_TARGET_PAGE, "Main", 0),
        ),
        vec![declaration_at(&leaf_uri, IMPORT_TARGET_LEAF, "Main", 0)],
        "a default import follows the two-hop default re-export",
    );
    assert_eq!(
        definitions(
            &snapshot,
            &page_uri,
            position_of(IMPORT_TARGET_PAGE, "local", 0),
        ),
        vec![declaration_at(&leaf_uri, IMPORT_TARGET_LEAF, "pair", 0)],
        "an aliased named import follows aliases through both barrels",
    );
    assert_eq!(
        definitions(
            &snapshot,
            &page_uri,
            position_of(IMPORT_TARGET_PAGE, "all", 0),
        ),
        vec![leaf_module.clone()],
        "a namespace import names the module, not a same-named declaration",
    );
    assert_eq!(
        definitions(
            &snapshot,
            &page_uri,
            position_of(IMPORT_TARGET_PAGE, "bucket", 0),
        ),
        vec![leaf_module.clone()],
        "a namespace re-export forwards the module through the barrel chain",
    );
    assert_eq!(
        definitions(
            &snapshot,
            &barrel_uri,
            position_of(IMPORT_TARGET_BARREL, "api", 0),
        ),
        vec![leaf_module.clone()],
        "the namespace barrel's own alias token names the forwarded module",
    );
    assert_eq!(
        definitions(&snapshot, &page_uri, inside(IMPORT_TARGET_PAGE, "./top")),
        vec![module_location(&top, IMPORT_TARGET_TOP)],
        "the direct specifier and its import bindings share the target module",
    );
    assert_eq!(
        definitions(&snapshot, &top_uri, inside(IMPORT_TARGET_TOP, "./barrel"),),
        vec![module_location(&barrel, IMPORT_TARGET_BARREL)],
        "a named re-export specifier names the barrel module",
    );
    assert_eq!(
        definitions(
            &snapshot,
            &barrel_uri,
            inside(IMPORT_TARGET_BARREL, "./leaf"),
        ),
        vec![leaf_module],
        "the full span skips a file header and runs through the last declaration",
    );
}

// ---------------------------------------------------------------- boundary

/// The answer belongs to the whole string token: the opening quote, the first,
/// a middle and the last character of the content, and the closing quote all
/// answer the same location, while a caret past the closing quote is outside
/// the specifier and answers nothing.
#[test]
fn every_position_inside_the_quotes_answers_the_same_target() {
    let mut session = Session::new();
    let uri = session.open_context();
    let snapshot = session.host.snapshot();
    let target = module_location(
        &session.sdk_path("application/EventHub.d.ts"),
        sdk_text("application/EventHub.d.ts"),
    );

    let quoted = "'./EventHub'";
    let quote = position_of_any(CONTEXT, quoted, 0);
    let opening_quote = quote;
    let closing_quote = lsp_types::Position {
        line: quote.line,
        character: quote.character + quoted.len() as u32 - 1,
    };
    let first_content = inside(CONTEXT, "./EventHub");
    let middle = lsp_types::Position {
        line: first_content.line,
        character: first_content.character + 3,
    };
    let last_content = lsp_types::Position {
        line: closing_quote.line,
        character: closing_quote.character - 1,
    };
    let after = lsp_types::Position {
        line: quote.line,
        character: quote.character + quoted.len() as u32,
    };
    for at in [
        opening_quote,
        first_content,
        middle,
        last_content,
        closing_quote,
    ] {
        assert_eq!(
            definitions(&snapshot, &uri, at),
            vec![target.clone()],
            "position {at:?} is inside the specifier token"
        );
    }
    assert!(
        definitions(&snapshot, &uri, after).is_empty(),
        "a caret past the closing quote is not in the specifier"
    );
}

/// Import **names** keep the answer they already had: the exported declaration
/// of the target module, for a default, a named and a `type`-only binding, and
/// for a use site of one of them. The module-path reader must not have taken
/// that over.
#[test]
fn import_names_still_answer_the_exported_declaration() {
    let mut session = Session::new();
    let uri = session.open_context();
    let snapshot = session.host.snapshot();

    // The caret sits on the binding token of each clause; the target's
    // declaration is a whole-word occurrence 0 in its own file.
    let cases = [
        ("EventHub", 0, "application/EventHub.d.ts", "EventHub"),
        (
            "ApplicationInfo",
            0,
            "bundleManager/ApplicationInfo.d.ts",
            "ApplicationInfo",
        ),
        (
            "ApplicationContext",
            0,
            "application/ApplicationContext.d.ts",
            "ApplicationContext",
        ),
    ];
    for (needle, occurrence, target, declared) in cases {
        let target_text = sdk_text(target);
        assert_eq!(
            definitions(&snapshot, &uri, position_of(CONTEXT, needle, occurrence)),
            vec![declaration_at(
                &path_to_uri(&session.sdk_path(target)),
                target_text,
                declared,
                0
            )],
            "the import name {needle:?} answers its exported declaration"
        );
    }

    // The use site inside the declaration body resolves through the same
    // binding: occurrence 2 is the annotation, not the specifier string
    // (occurrence 1) of the import clause.
    let event_hub = session.sdk_path("application/EventHub.d.ts");
    assert_eq!(
        definitions(&snapshot, &uri, position_of(CONTEXT, "EventHub", 2)),
        vec![declaration_at(
            &path_to_uri(&event_hub),
            sdk_text("application/EventHub.d.ts"),
            "EventHub",
            0
        )],
        "a use of the imported name resolves to the same declaration"
    );
}

/// The answer does not depend on what the client has open, on whether the
/// project table is complete, or on how often it asks: without a preload, after
/// one, with the target open beside the declaration, after closing the target,
/// and after closing the declaration itself, the location is the same one.
#[test]
fn the_answer_is_stable_across_open_close_and_a_completed_table() {
    let mut session = Session::new();
    let position = inside(CONTEXT, "./EventHub");
    let target = module_location(
        &session.sdk_path("application/EventHub.d.ts"),
        sdk_text("application/EventHub.d.ts"),
    );

    // Without a preload: the `didOpen` closure load publishes the targets.
    let uri = session.open_context();
    assert_eq!(
        definitions(&session.host.snapshot(), &uri, position),
        vec![target.clone()]
    );

    session.host.preload_project();
    assert_eq!(
        definitions(&session.host.snapshot(), &uri, position),
        vec![target.clone()]
    );

    let target_path = session.sdk_path("application/EventHub.d.ts");
    let target_uri = session.open(&target_path, sdk_text("application/EventHub.d.ts"));
    assert_eq!(
        definitions(&session.host.snapshot(), &uri, position),
        vec![target.clone()]
    );
    assert!(session.host.close(&target_uri));
    assert_eq!(
        definitions(&session.host.snapshot(), &uri, position),
        vec![target.clone()]
    );

    // Closing the declaring document leaves its published input in place, so
    // the answer is the one the open buffer gave.
    assert!(session.host.close(&uri));
    assert_eq!(
        definitions(&session.host.snapshot(), &uri, position),
        vec![target]
    );
}

// ---------------------------------------------------------------- failure

/// A specifier the resolver cannot select answers nothing: a file that does not
/// exist, and a relative path that climbs out of both the project root and the
/// SDK's declaration trees. The escaping target is published as an input first,
/// so the refusal is the containment rule and not a missing file.
#[test]
fn an_unresolvable_or_escaping_specifier_answers_nothing() {
    let mut session = Session::new();
    let missing = "import { gone } from './NotThere';\nexport declare const kept: number;\n";
    let escaping = format!(
        "import {{ outside }} from '{ESCAPING_SPECIFIER}';\nexport declare const kept: number;\n"
    );
    let cases = [
        ("application/Missing.d.ts", missing, "./NotThere", "gone"),
        (
            "application/Escaping.d.ts",
            escaping.as_str(),
            ESCAPING_SPECIFIER,
            "outside",
        ),
    ];
    for (rel, text, _, _) in cases {
        session.io.add_file(session.sdk_path(rel), text);
    }
    // The escaping target **is** a published input: absent it, the empty answer
    // below would prove nothing about containment.
    let outside = Path::new("/arkts fixture").join(OUTSIDE_REL);
    session.io.add_file(outside.clone(), OUTSIDE);
    session.host.load_reachable(std::slice::from_ref(&outside));
    assert!(
        session.host.snapshot().text_for_path(&outside).is_some(),
        "the escaping target is published before the query"
    );

    for (rel, text, specifier, name) in cases {
        let uri = session.open(&session.sdk_path(rel), text);
        let snapshot = session.host.snapshot();
        assert!(
            definitions(&snapshot, &uri, inside(text, specifier)).is_empty(),
            "{specifier:?} must answer nothing"
        );
        // The *name* of an unresolved import keeps its historical in-file
        // fallback: the binding token, never a fabricated remote location.
        assert_eq!(
            definitions(&snapshot, &uri, position_of(text, name, 0)),
            vec![declaration_at(&uri, text, name, 0)],
            "an unresolved binding falls back to its own token"
        );
    }
}

const PACKAGE_MISSING_PAGE: &str =
    "import { gone } from 'missing-package';\nexport const kept = gone;\n";
const BAD_BARREL: &str = "export { broken } from './absent';\n";
const CYCLE_A: &str = "export { value } from './cycle-b';\n";
const CYCLE_B: &str = "export { value } from './cycle-a';\n";
const CYCLE_PAGE: &str = "import { broken } from './bad';\nimport { value } from './cycle-a';\n\
     export const kept = [broken, value];\n";

/// A missing package stays empty at its specifier, a bad barrel still names its
/// own module, and a re-export cycle terminates without replacing either module
/// target with an in-file symbol.
#[test]
fn missing_packages_bad_barrels_and_cycles_fail_closed_without_losing_module_identity() {
    let mut session = Session::new();
    let page = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Failures.ets");
    let missing = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Missing.ets");
    let bad = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/bad.ts");
    let cycle_a = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/cycle-a.ts");
    let cycle_b = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/cycle-b.ts");
    session.io.add_file(&missing, PACKAGE_MISSING_PAGE);
    session.io.add_file(&bad, BAD_BARREL);
    session.io.add_file(&cycle_a, CYCLE_A);
    session.io.add_file(&cycle_b, CYCLE_B);
    session.io.add_file(&page, CYCLE_PAGE);
    session.host.preload_project();
    let missing_uri = session.open(&missing, PACKAGE_MISSING_PAGE);
    let page_uri = session.open(&page, CYCLE_PAGE);
    let snapshot = session.host.snapshot();

    assert!(
        definitions(
            &snapshot,
            &missing_uri,
            position_of(PACKAGE_MISSING_PAGE, "missing-package", 0),
        )
        .is_empty(),
        "a missing package has no symbol fallback",
    );
    assert_eq!(
        definitions(&snapshot, &page_uri, inside(CYCLE_PAGE, "./bad")),
        vec![module_location(&bad, BAD_BARREL)],
        "the bad barrel still names its own module",
    );
    assert_eq!(
        definitions(&snapshot, &page_uri, inside(CYCLE_PAGE, "./cycle-a")),
        vec![module_location(&cycle_a, CYCLE_A)],
        "a cyclic re-export target remains the module the specifier named",
    );
    assert_eq!(
        definitions(&snapshot, &page_uri, inside(CYCLE_PAGE, "./cycle-a")),
        vec![module_location(&cycle_a, CYCLE_A)],
        "repetition terminates with the same answer",
    );
}

/// A materialized fixture owns its directory; dropping it removes every file
/// and directory the test created.
#[test]
fn materialized_fixtures_clean_up_after_the_test() {
    let root = {
        let materialized = fixture().materialize().expect("the fixture materializes");
        let root = materialized.root.clone();
        assert!(root.is_dir(), "the fixture exists while it is owned");
        root
    };
    assert!(!root.exists(), "dropping the fixture removes its temp tree");
}

/// A target the inputs never published answers nothing, and the query reads
/// nothing trying: with the project load budget spent before the declaration's
/// closure walk, the declaration is an open document while its import targets
/// are not published, and definition fails closed instead of reading the disk.
#[test]
fn an_unpublished_target_answers_nothing_and_reads_nothing() {
    let mut session = Session::with_budget(Some(LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    }));
    let uri = session.open_context();
    let target = session.sdk_path("application/EventHub.d.ts");
    assert!(
        session.host.snapshot().text_for_path(&target).is_none(),
        "the spent budget left the import target unpublished"
    );

    let position = inside(CONTEXT, "./EventHub");
    let reads = session.io.read_count();
    assert!(definitions(&session.host.snapshot(), &uri, position).is_empty());
    assert_eq!(
        session.io.read_count(),
        reads,
        "a definition answer never reads the provider"
    );
}

// ---------------------------------------------------------------- strings

/// An ordinary string is not a module specifier, however much it spells one: a
/// variable initializer, an array element, a call argument, an object key and a
/// `require` argument all answer nothing, while the same text in the import
/// clause above them answers its file.
#[test]
fn an_ordinary_string_is_never_a_module_specifier() {
    let text = "\
import { util } from './util';
const label = './util';
const list = ['./util'];
const call = pick('./util');
const key = { './util': 1 };
const required = require('./util');
";
    let rel = "entry/src/main/ets/pages/Strings.ets";
    let mut session = Session::new();
    session.io.add_file(Path::new(PROJECT_ROOT).join(rel), text);
    session.host.preload_project();
    let uri = session.open(&Path::new(PROJECT_ROOT).join(rel), text);
    let snapshot = session.host.snapshot();

    // The import clause's own specifier is the positive control.
    assert_eq!(
        definitions(&snapshot, &uri, inside(text, "./util")),
        vec![module_location(
            &Path::new(PROJECT_ROOT).join(UTIL_REL),
            UTIL
        )],
    );
    // Occurrences 1..=5 are the non-clause strings, in source order.
    for occurrence in 1..=5 {
        let at = position_of_any(text, "'./util'", occurrence);
        let at = lsp_types::Position {
            line: at.line,
            character: at.character + 1,
        };
        assert!(
            definitions(&snapshot, &uri, at).is_empty(),
            "occurrence {occurrence} of the string is not a module specifier"
        );
    }
}

// ---------------------------------------------------------------- query cost

/// The specifier reader is as pure as the anchor beside it: the SDK paths and
/// the import names both answer with **zero** provider reads, and the
/// percent-encoded URI a toolchain path with a space produces is the key the
/// answers come back under.
#[test]
fn definition_reads_no_input_and_keeps_the_encoded_uri() {
    let mut session = Session::new();
    session.host.preload_project();
    let uri = session.open_context();
    let snapshot = session.host.snapshot();
    assert!(
        uri.contains("%20"),
        "the fixture's SDK root has a space, so the URI is encoded: {uri}"
    );

    let reads = session.io.read_count();
    for &(specifier, _) in SDK_IMPORTS {
        assert_eq!(
            definitions(&snapshot, &uri, inside(CONTEXT, specifier)).len(),
            1
        );
    }
    assert_eq!(
        definitions(&snapshot, &uri, position_of(CONTEXT, "EventHub", 0)).len(),
        1
    );
    assert_eq!(
        session.io.read_count(),
        reads,
        "definition answered with no provider read at all"
    );
}

/// A materialized fixture is the real thing on disk: after every query the
/// declaration's bytes and mtime are exactly what the fixture wrote, because
/// the feature only ever reads published inputs.
#[test]
fn a_materialized_sdk_declaration_is_never_modified() {
    let materialized = fixture().materialize().expect("the fixture materializes");
    let io = materialized.mem_io();
    let project = Arc::new(
        ProjectModel::discover_with_error(&materialized.project_root)
            .expect("the fixture project discovers"),
    );
    let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.preload_project();

    let declaration = materialized.sdk_path(CONTEXT_REL);
    let before = std::fs::metadata(&declaration).expect("the declaration's metadata");
    let before_mtime = before.modified().expect("an mtime");
    let before_text = std::fs::read_to_string(&declaration).expect("the declaration's text");

    let uri = path_to_uri(&declaration);
    host.open_document(Document::from_path(uri.clone(), &declaration, 1, CONTEXT));
    let snapshot = host.snapshot();
    for &(specifier, _) in SDK_IMPORTS.iter().chain(SDK_CLAUSES) {
        assert_eq!(
            definitions(&snapshot, &uri, inside(CONTEXT, specifier)).len(),
            1,
            "the caret in {specifier:?} answers its target"
        );
    }

    let after = std::fs::metadata(&declaration).expect("the declaration's metadata");
    assert_eq!(
        std::fs::read_to_string(&declaration).expect("the declaration's text"),
        before_text,
        "the SDK declaration's bytes are untouched"
    );
    assert_eq!(
        after.modified().expect("an mtime"),
        before_mtime,
        "the SDK declaration's mtime is untouched"
    );
}

/// A clause the parser recovered **without** a specifier records `None` for its
/// span, and the reader skips it rather than inventing one: the caret on such a
/// clause's name keeps the symbol answer. This is also the one shape that makes
/// the reader's "no specifier span" arm reachable, so the test asserts the
/// fixture really produces it.
#[test]
fn a_recovered_clause_without_a_specifier_is_skipped() {
    let text = "import { kept } from;\nexport declare const use = kept;\n";
    let rel = "entry/src/main/ets/pages/Broken.ets";
    let path = Path::new(PROJECT_ROOT).join(rel);
    let mut session = Session::new();
    session.io.add_file(path.clone(), text);
    session.host.preload_project();
    let uri = session.open(&path, text);
    let snapshot = session.host.snapshot();

    let graph = arkts_lsp::analysis::module_graph::ModuleGraph::new(&snapshot);
    let file = graph.load(&path).expect("the recovered file loads");
    assert!(
        file.tree
            .import_clauses
            .iter()
            .any(|clause| clause.specifier_range.is_none()),
        "the fixture records a clause with no specifier span: {:?}",
        file.tree.import_clauses
    );

    // The name of the specifier-less clause answers its own binding token: an
    // unresolved import falls back in-file, and no phantom module is answered.
    assert_eq!(
        definitions(&snapshot, &uri, position_of(text, "kept", 0)),
        vec![declaration_at(&uri, text, "kept", 0)],
    );
}

/// A document no input holds — never opened, never published — answers nothing
/// at all: the reader has no clause record to ask and the anchor no module to
/// read, so the request fails closed instead of faulting.
#[test]
fn a_document_no_input_holds_answers_nothing() {
    let mut session = Session::new();
    session.host.preload_project();
    let snapshot = session.host.snapshot();
    let unknown = path_to_uri(&Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Absent.ets"));

    assert!(definitions(&snapshot, &unknown, inside(CONTEXT, "./EventHub")).is_empty());
    assert!(
        definitions(
            &snapshot,
            &unknown,
            lsp_types::Position {
                line: 0,
                character: 0
            }
        )
        .is_empty()
    );
}

// ------------------------------------------------------- references on a specifier

/// The extra project files the reverse-edge tests publish: a second importer of
/// `./util`, a re-export clause (`export … from`) and an established dynamic
/// import. Each names the same module under a different clause shape, so the
/// reference answer is the union of the shapes and not one clause kind.
const SECOND_IMPORTER: &str = "import { util } from './util';\nexport const other = util;\n";
const RE_EXPORTING_BARREL: &str = "export { util } from './util';\n";
const LAZY_IMPORTER: &str = "export const loaded = import('./util');\n";

/// The content-span location of `needle` in the file at `path`: the documented
/// protocol range excludes the quoting delimiters, which is what
/// [`range_of`]'s needle (the content text) measures.
fn specifier_location(
    path: &Path,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> lsp_types::Location {
    lsp_types::Location {
        uri: path_to_uri(path).parse().expect("a valid URI"),
        range: range_of(text, needle, occurrence),
    }
}

/// Publish the page, its imported module and the three extra edge shapes, and
/// answer the page's URI and snapshot.
fn reverse_edge_session() -> (Session, String) {
    let mut session = Session::new();
    let page = Path::new(PROJECT_ROOT).join(PAGE_REL);
    let other = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Other.ets");
    let barrel = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Barrel.ets");
    let lazy = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Lazy.ets");
    session.io.add_file(other, SECOND_IMPORTER);
    session.io.add_file(barrel, RE_EXPORTING_BARREL);
    session.io.add_file(lazy, LAZY_IMPORTER);
    session.host.preload_project();
    let uri = session.open(&page, PAGE);
    (session, uri)
}

/// Every specifier edge that resolves to the target module is a reference:
/// the queried clause, a second file's import clause, a re-export clause and
/// an established dynamic import, each on its specifier's content span. The
/// declared module's own file is **not** a reference.
#[test]
fn references_on_a_specifier_answer_every_edge_to_the_module() {
    let (mut session, uri) = reverse_edge_session();
    let irrelevant = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Irrelevant.ets");
    session.open(&irrelevant, "import './absent';");
    let snapshot = session.host.snapshot();
    let page = Path::new(PROJECT_ROOT).join(PAGE_REL);
    let other = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Other.ets");
    let barrel = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Barrel.ets");
    let lazy = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Lazy.ets");

    let mut expected = vec![
        specifier_location(&page, PAGE, "./util", 0),
        specifier_location(&other, SECOND_IMPORTER, "./util", 0),
        specifier_location(&barrel, RE_EXPORTING_BARREL, "./util", 0),
        specifier_location(&lazy, LAZY_IMPORTER, "./util", 0),
    ];
    expected.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));

    let imports = arkts_lsp::analysis::query::QueryKind::ModuleImports;
    let before = snapshot.query_stat(imports);
    assert_eq!(
        references(&snapshot, &uri, inside(PAGE, "./util"), true),
        expected,
        "the module reference set is every resolving specifier edge"
    );
    assert_eq!(
        snapshot.query_stat(imports),
        before,
        "specifier search reads the parse's named edges without extracting bindings"
    );

    let warm = session.host.snapshot();
    let parse = arkts_lsp::analysis::query::QueryKind::Parse;
    let warm_before = warm.query_stat(parse);
    assert_eq!(
        references(&warm, &uri, inside(PAGE, "./util"), true),
        expected
    );
    let warm_after = warm.query_stat(parse);
    let cold_after = snapshot.query_stat(parse);
    assert!(
        warm_after.hits + warm_after.executions - warm_before.hits - warm_before.executions
            < cold_after.hits + cold_after.executions,
        "a second request should parse only the anchor and candidate files"
    );

    let added = "import './util';";
    session.open(&irrelevant, added);
    expected.push(specifier_location(&irrelevant, added, "./util", 0));
    expected.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    assert_eq!(
        references(&session.host.snapshot(), &uri, inside(PAGE, "./util"), true),
        expected,
        "an unrelated file becoming an importer invalidates the candidate set"
    );
    assert!(matches!(
        warm.dependencies_are_fresh(),
        arkts_lsp::analysis::dependencies::DependencyVerdict::Stale { .. }
    ));

    let edited = LAZY_IMPORTER.replace("./util", "./unresolved");
    let lazy_uri = session.open(&lazy, &edited);
    expected.retain(|location| location.uri.as_str() != lazy_uri);
    assert_eq!(
        references(&session.host.snapshot(), &uri, inside(PAGE, "./util"), true),
        expected,
        "an open overlay replaces the published file's old dynamic edge"
    );
}

/// `includeDeclaration` has no declaration token to add for a module: the two
/// contexts answer the same set (the installed server's observed answer for
/// `includeDeclaration: true` is exactly these specifier edges).
#[test]
fn module_references_ignore_include_declaration() {
    let (session, uri) = reverse_edge_session();
    let snapshot = session.host.snapshot();
    let with_declaration = references(&snapshot, &uri, inside(PAGE, "./util"), true);
    let without_declaration = references(&snapshot, &uri, inside(PAGE, "./util"), false);
    assert_eq!(with_declaration, without_declaration);
    assert!(!with_declaration.is_empty());
    assert!(
        with_declaration.iter().all(|location| {
            // Every answer is a specifier content span, never a declaration
            // token: a range in the target file would mean a symbol leaked in.
            !location.uri.as_str().ends_with("/util.ts")
        }),
        "a module reference never answers the target file itself: {with_declaration:?}"
    );
}

/// An ordinary string, an array element, a call argument, an object key and a
/// `require` argument are not module specifiers: a references request on them
/// answers nothing, while the import clause's own specifier above them answers
/// the module edge.
#[test]
fn references_on_an_ordinary_string_answer_nothing() {
    let text = "\
import { util } from './util';
const label = './util';
const list = ['./util'];
const call = pick('./util');
const key = { './util': 1 };
const required = require('./util');
";
    let rel = "entry/src/main/ets/pages/ReferenceStrings.ets";
    let path = Path::new(PROJECT_ROOT).join(rel);
    let mut session = Session::new();
    session.io.add_file(path.clone(), text);
    session.host.preload_project();
    let uri = session.open(&path, text);
    let snapshot = session.host.snapshot();

    // The fixture page imports the same module, so the module's edge set is
    // both files' clause specifiers — and no ordinary string joins it.
    let mut expected = vec![
        specifier_location(&path, text, "./util", 0),
        specifier_location(&Path::new(PROJECT_ROOT).join(PAGE_REL), PAGE, "./util", 0),
    ];
    expected.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));
    assert_eq!(
        references(&snapshot, &uri, inside(text, "./util"), true),
        expected,
        "the clause's specifier is the only module edge"
    );
    for occurrence in 1..=5 {
        let at = position_of_any(text, "'./util'", occurrence);
        let at = lsp_types::Position {
            line: at.line,
            character: at.character + 1,
        };
        assert!(
            references(&snapshot, &uri, at, true).is_empty(),
            "occurrence {occurrence} of the string is not a module specifier"
        );
    }
}

/// An unresolvable specifier answers the empty list and **never** falls back to
/// a same-named symbol of the importing file: the symbol binding next to the
/// specifier keeps its own answer independently.
#[test]
fn references_on_an_unresolvable_specifier_answer_nothing() {
    let text = "import { missing } from './nowhere';\nconst kept = missing;\n";
    let rel = "entry/src/main/ets/pages/UnresolvedSpecifier.ets";
    let path = Path::new(PROJECT_ROOT).join(rel);
    let mut session = Session::new();
    session.io.add_file(path.clone(), text);
    session.host.preload_project();
    let uri = session.open(&path, text);
    let snapshot = session.host.snapshot();

    assert!(
        references(&snapshot, &uri, inside(text, "./nowhere"), true).is_empty(),
        "an unresolved module is no module reference"
    );
    // The same-named binding is still an ordinary symbol: its own references
    // answer the binding and its use site, independent of the module path.
    let binding = references(&snapshot, &uri, position_of(text, "missing", 0), true);
    assert!(
        binding
            .iter()
            .any(|location| location.range == range_of(text, "missing", 1)),
        "the binding's own use site is still answered: {binding:?}"
    );
}

/// `rename` keeps its independent semantics: a module specifier is no rename
/// target (the edit would leave the specifier spelling the old module), so
/// `prepareRename` answers `null` and the module path's ordinary strings are
/// untouched by the reference reader.
#[test]
fn rename_on_a_specifier_is_still_refused() {
    let (session, uri) = reverse_edge_session();
    let snapshot = session.host.snapshot();
    assert!(
        prepare_rename(&snapshot, &uri, inside(PAGE, "./util")).is_none(),
        "a module specifier is not a rename target"
    );
}

/// A caret inside an expression-position **dynamic import literal**
/// (`import('./util')`) names the same module the static clauses name: the
/// answer is the same specifier-edge set (the dynamic edge itself included),
/// not the target declaration's symbol references.
#[test]
fn references_on_a_dynamic_import_literal_answer_every_edge_to_the_module() {
    let (mut session, _page) = reverse_edge_session();
    let lazy = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Lazy.ets");
    let lazy_uri = session.open(&lazy, LAZY_IMPORTER);
    let snapshot = session.host.snapshot();
    let page = Path::new(PROJECT_ROOT).join(PAGE_REL);
    let other = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Other.ets");
    let barrel = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Barrel.ets");

    let mut expected = vec![
        specifier_location(&page, PAGE, "./util", 0),
        specifier_location(&other, SECOND_IMPORTER, "./util", 0),
        specifier_location(&barrel, RE_EXPORTING_BARREL, "./util", 0),
        specifier_location(&lazy, LAZY_IMPORTER, "./util", 0),
    ];
    expected.sort_by_key(|location| (location.uri.as_str().to_owned(), location.range.start));

    let at = inside(LAZY_IMPORTER, "./util");
    assert_eq!(
        references(&snapshot, &lazy_uri, at, true),
        expected,
        "the dynamic literal's module reference set is every resolving specifier edge"
    );
    assert_eq!(
        references(&snapshot, &lazy_uri, at, false),
        expected,
        "a module has no declaration token, so both contexts answer the same set"
    );
    // The caret's right boundary (after the closing quote) still names the
    // literal, exactly as the dynamic-import anchor accepts it.
    let boundary = position_of_any(LAZY_IMPORTER, "'./util'", 0);
    let boundary = lsp_types::Position {
        line: boundary.line,
        character: boundary.character + "".len() as u32 + "./util".len() as u32 + 2,
    };
    assert_eq!(references(&snapshot, &lazy_uri, boundary, true), expected);
}

/// The cold gate classifies a dynamic literal like a static specifier: the
/// established project target skips the import surface/member candidates; an
/// unestablished dynamic edge keeps the historical preparation (a missing
/// publication or an incomplete extraction may be the cause), so it never turns
/// into an empty answer.
#[test]
fn dynamic_specifier_caret_is_cold_gated() {
    let (mut session, _page) = reverse_edge_session();
    let lazy = Path::new(PROJECT_ROOT).join("entry/src/main/ets/pages/Lazy.ets");
    let lazy_uri = session.open(&lazy, LAZY_IMPORTER);

    let unresolved_text = "export const missing = import('./nowhere');\n";
    let unresolved_rel = "entry/src/main/ets/pages/UnresolvedDynamic.ets";
    let unresolved_path = Path::new(PROJECT_ROOT).join(unresolved_rel);
    session
        .io
        .add_file(unresolved_path.clone(), unresolved_text);
    let unresolved_uri = session.open(&unresolved_path, unresolved_text);
    let snapshot = session.host.snapshot();

    assert_eq!(
        cold_gate(&snapshot, &lazy_uri, inside(LAZY_IMPORTER, "./util")),
        ReferencesGate::DynamicSpecifier,
        "an established project target is provably answerable without preparation"
    );
    assert_eq!(
        cold_gate(
            &snapshot,
            &unresolved_uri,
            inside(unresolved_text, "./nowhere")
        ),
        ReferencesGate::Project,
        "an unestablished dynamic edge keeps the historical wait"
    );
    // The same question at a non-specifier position is not gated by the
    // dynamic reader at all.
    assert_ne!(
        cold_gate(
            &snapshot,
            &lazy_uri,
            position_of(LAZY_IMPORTER, "loaded", 0)
        ),
        ReferencesGate::DynamicSpecifier
    );
}
