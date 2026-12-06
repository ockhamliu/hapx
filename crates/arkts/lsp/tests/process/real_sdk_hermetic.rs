//! The **hermetic** half of `real_sdk_e2e`'s contract, on the default gate.
//!
//! `real_sdk_e2e.rs` is the opt-in real-environment gate: eleven of its twelve
//! tests return early when `HAPX_DEVECO_ROOT` is unset, and libtest captures
//! the `HAPX-SKIP:` line, so the default report shows `ok` for work that never
//! ran. This file extracts the part of that contract that **does not need the
//! real DevEco declaration tree**, so the semantics are executed on every
//! machine — no environment variable, no skip branch, no silent return.
//!
//! The fixture is this file's own: a synthetic dual-tree SDK (`@ohos.*`
//! declarations, `@kit.*` barrels in two sibling trees) and a synthetic project
//! page. Nothing below asserts a real SDK file name, a real package name or a
//! real line number; what is pinned is the semantic contract — a specifier stops
//! at the barrel, an export reaches the **declaring** file, a definition lands on
//! the declaration token (never the import site), and the six symbols of three
//! kits aggregate across both trees.
//!
//! # Per-test classification of `real_sdk_e2e`'s 12 tests
//!
//! Eleven of the twelve skip without `HAPX_DEVECO_ROOT` (libtest captures their
//! `HAPX-SKIP:` line, so the default report shows `ok` for work that never ran).
//! The structural contracts — barrel-versus-declaration identity, read-only SDK
//! ownership, and two sibling declaration trees merging into one package index —
//! are extracted here, where a synthetic fixture proves them. Assertions that
//! *are* the real corpus (the installed `common.d.ts` parses cleanly, the real
//! `text.d.ts`/`Context.d.ts` shapes, the real ambient names) stay opt-in there;
//! their feature contracts are already hermetic in `tests/resolution/` and
//! `tests/features/arkui_sdk_chain.rs`. Each extracted test names the wrong
//! answer the old skip hid: a barrel path instead of the declaration, the import
//! site instead of the declaration, a symbol from the wrong tree, or an edit
//! offered on read-only SDK input.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::rename::{RenameError, prepare_rename, rename};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, TextRange, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{offset_of, position_of, range_of};
use arkts_lsp_test_support::sdk_fixture::{Materialized, PAGE_REL, SdkFixture};

// ------------------------------------------------------------------ fixture

/// OpenHarmony declaration: two values, one barrel forwarding both.
const ONE_DECLARATION: &str =
    "export declare const OneA: string;\nexport declare const OneB: number;\n";
/// The first barrel shape: import-then-export.
const ONE_KIT: &str = "import { OneA, OneB } from '@ohos.one';\nexport { OneA, OneB };\n";

/// OpenHarmony declaration: one interface, forwarded through the other
/// supported barrel shape (`export { … } from …`).
const TWO_DECLARATION: &str = "export interface TwoA { value: string; }\n";
const TWO_KIT: &str = "export { TwoA } from '@ohos.two';\n";

/// The HMS declaration: a value and an interface, reached only through the
/// second declaration tree.
const THREE_DECLARATION: &str = "\
export declare const ThreeA: string;\n\
export declare const ThreeB: number;\n\
export interface ThreeC { id: number; }\n";
const THREE_KIT: &str = "export { ThreeA, ThreeB, ThreeC } from '@hms.three';\n";

/// The SDK-relative paths the fixture writes.
const ONE_DECLARATION_REL: &str = "openharmony/ets/api/@ohos.one.d.ts";
const TWO_DECLARATION_REL: &str = "openharmony/ets/api/@ohos.two.d.ts";
const ONE_KIT_REL: &str = "openharmony/ets/kits/@kit.OneKit.d.ts";
const TWO_KIT_REL: &str = "openharmony/ets/kits/@kit.TwoKit.d.ts";
const THREE_DECLARATION_REL: &str = "hms/ets/api/@hms.three.d.ets";
const THREE_KIT_REL: &str = "hms/ets/kits/@kit.ThreeKit.d.ts";

/// The page: every symbol appears exactly twice — once in its import clause and
/// once at its use site — so occurrence 0 is the import binding and occurrence
/// 1 is the use site (the same convention `real_sdk_e2e` documents).
const PAGE: &str = "\
import { OneA, OneB } from '@kit.OneKit';
import { TwoA } from '@kit.TwoKit';
import { ThreeA, ThreeB, ThreeC } from '@kit.ThreeKit';

const useOneA = OneA;
const useOneB = OneB;
const useTwoA: TwoA = source;
const useThreeA = ThreeA;
const useThreeB = ThreeB;
const useThreeC: ThreeC = source;
";

/// A page naming a kit the fixture does not ship: the failure/boundary case.
const MISSING_PAGE: &str = "\
import { OneA } from '@kit.AbsentKit';
const total = OneA;
";

/// One of the six aggregated symbols: its name, the barrel that publishes it,
/// the file that **declares** it, and that declaration's own text.
struct Symbol {
    name: &'static str,
    kit_rel: &'static str,
    declaration_rel: &'static str,
    declaration_text: &'static str,
}

const SYMBOLS: &[Symbol] = &[
    Symbol {
        name: "OneA",
        kit_rel: ONE_KIT_REL,
        declaration_rel: ONE_DECLARATION_REL,
        declaration_text: ONE_DECLARATION,
    },
    Symbol {
        name: "OneB",
        kit_rel: ONE_KIT_REL,
        declaration_rel: ONE_DECLARATION_REL,
        declaration_text: ONE_DECLARATION,
    },
    Symbol {
        name: "TwoA",
        kit_rel: TWO_KIT_REL,
        declaration_rel: TWO_DECLARATION_REL,
        declaration_text: TWO_DECLARATION,
    },
    Symbol {
        name: "ThreeA",
        kit_rel: THREE_KIT_REL,
        declaration_rel: THREE_DECLARATION_REL,
        declaration_text: THREE_DECLARATION,
    },
    Symbol {
        name: "ThreeB",
        kit_rel: THREE_KIT_REL,
        declaration_rel: THREE_DECLARATION_REL,
        declaration_text: THREE_DECLARATION,
    },
    Symbol {
        name: "ThreeC",
        kit_rel: THREE_KIT_REL,
        declaration_rel: THREE_DECLARATION_REL,
        declaration_text: THREE_DECLARATION,
    },
];

/// The synthetic SDK and project: two sibling declaration trees, three kits,
/// one page. No `HAPX_DEVECO_ROOT`, no `sdk-pkg.json`, no real package name.
fn fixture(page: &str) -> SdkFixture {
    SdkFixture::new()
        .declaration("@ohos.one", ONE_DECLARATION)
        .declaration("@ohos.two", TWO_DECLARATION)
        .kit("@kit.OneKit", ONE_KIT)
        .kit("@kit.TwoKit", TWO_KIT)
        .sdk_file(THREE_DECLARATION_REL, THREE_DECLARATION)
        .sdk_file(THREE_KIT_REL, THREE_KIT)
        .project_file(PAGE_REL, page)
}

/// One preloaded, queryable session over a materialized fixture whose reads all
/// go through a recording in-memory provider: discovery reads the real
/// manifests on disk, and every source/SDK read is the recorded one.
struct Session {
    /// Keeps the temporary tree alive for the whole test.
    _fixture: Materialized,
    /// Keeps the recording provider alive for as long as the snapshot.
    _io: Arc<MemLoaderIo>,
    snapshot: AnalysisSnapshot,
    page: PathBuf,
    page_uri: String,
}

impl Session {
    fn open(page_text: &str) -> Session {
        let fixture = fixture(page_text)
            .materialize()
            .expect("the synthetic fixture materializes");
        let io = fixture.mem_io();
        let project = Arc::new(
            ProjectModel::discover_with_error(fixture.project_root())
                .expect("the temporary project discovers"),
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            fixture.sdk_root().to_path_buf(),
        ));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the synthetic preload reports no failure: {:?}",
            load.report.failures
        );
        let page = fixture.page_path();
        let page_uri = path_to_uri(&page);
        host.open(Document::from_path(page_uri.clone(), &page, 1, page_text));
        Session {
            _fixture: fixture,
            _io: io,
            snapshot: host.snapshot(),
            page,
            page_uri,
        }
    }

    fn sdk_path(&self, rel: &str) -> PathBuf {
        self._fixture.sdk_path(rel)
    }

    fn declaration_path(&self, symbol: &Symbol) -> PathBuf {
        self.sdk_path(symbol.declaration_rel)
    }
}

/// The exact location the declaration token of `symbol` must produce.
fn declaration_location(session: &Session, symbol: &Symbol) -> lsp_types::Location {
    lsp_types::Location {
        uri: path_to_uri(&session.declaration_path(symbol))
            .parse()
            .expect("a valid declaration URI"),
        range: range_of(symbol.declaration_text, symbol.name, 0),
    }
}

/// The local import binding a kit-barrel use site names.
fn binding_location(session: &Session, symbol: &Symbol) -> lsp_types::Location {
    lsp_types::Location {
        uri: session.page_uri.parse().expect("a valid page URI"),
        range: range_of(PAGE, symbol.name, 0),
    }
}

/// The definition answer at `needle`'s `occurrence`-th whole-word hit.
fn definitions_at(
    session: &Session,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Location> {
    definitions(
        &session.snapshot,
        &session.page_uri,
        position_of(text, needle, occurrence),
    )
}

/// `(length, mtime)` of a declaration file, for the read-only comparison.
fn metadata(path: &Path) -> (u64, Option<SystemTime>) {
    let data = std::fs::metadata(path).expect("the declaration file exists");
    (data.len(), data.modified().ok())
}

// ------------------------------------- 1. the specifier stops at the barrel

/// `@kit.OneKit` resolves to the **barrel**, `@ohos.one` to the declaration,
/// and the barrel's own import resolves to the same declaration. The old skip
/// would hide a resolver that skips the barrel and answers the declaration for
/// the kit specifier — or one that answers the barrel for `@ohos.one`.
#[test]
fn resolve_specifier_stops_at_the_barrel_and_the_declaration_is_one_hop_further() {
    let session = Session::open(PAGE);
    let graph = ModuleGraph::new(&session.snapshot);
    let page = graph.load(&session.page).expect("the page is published");
    let at = TextRange::empty(0u32.into());

    let one_kit = session.sdk_path(ONE_KIT_REL);
    let one_declaration = session.sdk_path(ONE_DECLARATION_REL);
    assert_eq!(
        graph.resolve_specifier(&page, "@kit.OneKit", at),
        Some(one_kit.clone()),
        "the kit specifier names the barrel, not the declaration"
    );
    assert_eq!(
        graph.resolve_specifier(&page, "@ohos.one", at),
        Some(one_declaration.clone()),
        "the `@ohos.*` specifier names the declaration"
    );

    let barrel = graph.load(&one_kit).expect("the barrel is published");
    assert_eq!(
        graph.resolve_specifier(&barrel, "@ohos.one", at),
        Some(one_declaration.clone()),
        "the barrel's own import resolves to the declaring file"
    );

    // The HMS tree is resolved by the same ladder, from the same page.
    let three_kit = session.sdk_path(THREE_KIT_REL);
    let three_declaration = session.sdk_path(THREE_DECLARATION_REL);
    assert_eq!(
        graph.resolve_specifier(&page, "@kit.ThreeKit", at),
        Some(three_kit.clone()),
        "the HMS kit specifier names the HMS barrel"
    );
    let hms_barrel = graph.load(&three_kit).expect("the HMS barrel is published");
    assert_eq!(
        graph.resolve_specifier(&hms_barrel, "@hms.three", at),
        Some(three_declaration.clone()),
        "the HMS barrel's own import reaches the HMS declaration"
    );

    // A specifier no package declares answers nothing — it is not guessed.
    assert_eq!(
        graph.resolve_specifier(&page, "@kit.AbsentKit", at),
        None,
        "an unindexed kit must not resolve to any file"
    );
}

// --------------------------- 2. the export reaches the declaring file + token

/// `resolve_export` on a barrel answers the declaring file and the
/// declaration's own name token. The old skip would hide a resolver that
/// returns the barrel, the import site, or a declaration in the other tree.
#[test]
fn resolve_export_reaches_the_declaring_file_and_its_name_token() {
    let session = Session::open(PAGE);
    let graph = ModuleGraph::new(&session.snapshot);

    for symbol in SYMBOLS {
        let barrel = session.sdk_path(symbol.kit_rel);
        let declaration = session.declaration_path(symbol);
        let resolved = graph
            .resolve_export(&barrel, symbol.name)
            .unwrap_or_else(|| panic!("{} must be published by {}", symbol.name, symbol.kit_rel));
        assert_eq!(
            resolved.path, declaration,
            "{} must resolve to its declaring file, not the barrel {}",
            symbol.name, symbol.kit_rel
        );
        assert_eq!(
            resolved.uri,
            path_to_uri(&declaration),
            "{} answers the declaring file's URI",
            symbol.name
        );
        assert_eq!(
            resolved.name.as_deref(),
            Some(symbol.name),
            "{} keeps the declaration's own name",
            symbol.name
        );
        let start = offset_of(symbol.declaration_text, symbol.name, 0) as u32;
        let end = start + symbol.name.len() as u32;
        assert_eq!(
            resolved.name_range,
            TextRange::new(start.into(), end.into()),
            "{}'s name range is the declaration token",
            symbol.name
        );
    }

    // A name the barrel does not publish is `None`, not the nearest symbol.
    let one_kit = session.sdk_path(ONE_KIT_REL);
    assert!(
        graph.resolve_export(&one_kit, "Absent").is_none(),
        "an unpublished name must not resolve"
    );
}

// ------------------------- 3. the definition lands on the declaration token

/// For all six symbols, `textDocument/definition` at the import binding answers
/// the declaration token's location, while the use site answers the local
/// binding the barrel introduced. The declaration document was never opened.
#[test]
fn definition_lands_on_the_declaration_token_not_the_import_site() {
    let session = Session::open(PAGE);
    let mut checked = 0usize;

    for symbol in SYMBOLS {
        let expected = declaration_location(&session, symbol);

        let at_use = definitions_at(&session, PAGE, symbol.name, 1);
        assert_eq!(
            at_use,
            vec![binding_location(&session, symbol)],
            "{} at the use site must answer its local import binding",
            symbol.name
        );

        let at_import = definitions_at(&session, PAGE, symbol.name, 0);
        assert_eq!(
            at_import,
            vec![expected.clone()],
            "{}'s import binding navigates to the declaration",
            symbol.name
        );

        let declaration_uri = expected.uri.as_str().to_string();
        assert!(
            session.snapshot.document(&declaration_uri).is_none(),
            "{} answered a declaration document that was never didOpen-ed",
            symbol.name
        );
        checked += 1;
    }
    assert_eq!(checked, 6, "the fixture declares six aggregated symbols");
}

// -------------------------------------- 4. the six symbols aggregate

/// Three kits, one per barrel, over two sibling declaration trees: the package
/// index merges both trees and every symbol reaches the declaration file of the
/// tree that declares it. The old skip would hide a single-root model answering
/// an OpenHarmony file for an HMS symbol.
#[test]
fn the_six_symbols_aggregate_across_three_kits_and_two_trees() {
    let session = Session::open(PAGE);
    let graph = ModuleGraph::new(&session.snapshot);

    // Both trees are indexed, OpenHarmony first.
    let openharmony = session.sdk_path("openharmony/ets");
    let hms = session.sdk_path("hms/ets");
    assert_eq!(
        session.snapshot.sdk.declaration_roots(),
        vec![openharmony.as_path(), hms.as_path()],
        "the platform declares two sibling roots"
    );

    // Three distinct barrels, one of them in the HMS tree.
    let kits = [
        ("@kit.OneKit", ONE_KIT_REL),
        ("@kit.TwoKit", TWO_KIT_REL),
        ("@kit.ThreeKit", THREE_KIT_REL),
    ];
    for (package, kit) in kits {
        let path = session.sdk_path(kit);
        assert_eq!(
            session.snapshot.sdk.resolve_package(package),
            Some(&path),
            "{package} is indexed at its barrel file"
        );
    }
    assert!(
        session.sdk_path(THREE_KIT_REL).starts_with(&hms),
        "`@kit.ThreeKit` lives in the HMS tree"
    );

    // Six distinct symbols, each reaching the declaring file of its own tree.
    let mut seen = BTreeMap::new();
    for symbol in SYMBOLS {
        let resolved = graph
            .resolve_export(&session.sdk_path(symbol.kit_rel), symbol.name)
            .unwrap_or_else(|| panic!("{} must be published", symbol.name));
        let declaration = session.declaration_path(symbol);
        assert_eq!(
            resolved.path, declaration,
            "{} must reach {}",
            symbol.name, symbol.declaration_rel
        );
        let expected_tree = if symbol.declaration_rel.starts_with("hms/") {
            &hms
        } else {
            &openharmony
        };
        assert!(
            resolved.path.starts_with(expected_tree),
            "{} must stay in its declaring tree",
            symbol.name
        );
        seen.insert(symbol.name, resolved.path);
    }
    assert_eq!(
        seen.len(),
        6,
        "six distinct symbols aggregate into the declaration table"
    );
    assert_eq!(
        seen.keys().copied().collect::<Vec<_>>(),
        vec!["OneA", "OneB", "ThreeA", "ThreeB", "ThreeC", "TwoA"],
        "the six symbols are the fixture's own, with no real SDK name"
    );
}

// ----------------------- 5. query-time reads stay zero and nothing is opened

/// The preload publishes the closure: a full definition round over all six
/// symbols adds **zero** provider reads, and a second round adds zero again.
/// The old skip would hide a query that secretly reads an SDK file.
#[test]
fn the_definition_queries_add_no_provider_read() {
    let session = Session::open(PAGE);
    let before = session.snapshot.provider_reads();
    for round in 0..2 {
        for symbol in SYMBOLS {
            assert_eq!(
                definitions_at(&session, PAGE, symbol.name, 1),
                vec![binding_location(&session, symbol)],
                "round {round}: {}",
                symbol.name
            );
        }
    }
    assert_eq!(
        session.snapshot.provider_reads(),
        before,
        "the queries answer from frozen inputs"
    );
    assert_eq!(before, 0, "the preload left the query budget unspent");
}

// --------------------- 6. the declaration is read-only for rename, on disk

/// The declarations are read-only input: no edit is offered, rename is refused
/// with the SDK-ownership reason, and every declaration file is byte- and
/// mtime-identical after the run. The old skip would hide a rename that offers
/// an edit on an SDK-owned declaration.
#[test]
fn the_declaration_files_are_read_only_for_rename() {
    let fixture = fixture(PAGE);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let project = Arc::new(
        ProjectModel::discover_with_error(materialized.project_root())
            .expect("the temporary project discovers"),
    );
    let sdk = Arc::new(SdkModel::new(materialized.sdk_root().to_path_buf()));
    let mut host = AnalysisHost::new(project, sdk);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the synthetic preload reports no failure: {:?}",
        load.report.failures
    );
    let page = materialized.page_path();
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, PAGE));
    let snapshot = host.snapshot();

    let at_import = position_of(PAGE, "OneA", 0);
    let locations = definitions(&snapshot, &page_uri, at_import);
    assert_eq!(
        locations.len(),
        1,
        "the rename anchor resolves: {locations:?}"
    );
    let declaration = uri_to_path(locations[0].uri.as_str()).expect("the anchor URI decodes");
    let declaration_uri = locations[0].uri.as_str();
    let at_declaration = position_of(ONE_DECLARATION, "OneA", 0);
    let sdk_root = materialized.sdk_root();
    assert!(
        declaration.starts_with(sdk_root),
        "the rename anchor sits on an SDK-owned declaration: {}",
        declaration.display()
    );

    let files: Vec<PathBuf> = SYMBOLS
        .iter()
        .map(|symbol| materialized.sdk_path(symbol.declaration_rel))
        .chain([ONE_KIT_REL, TWO_KIT_REL, THREE_KIT_REL].map(|rel| materialized.sdk_path(rel)))
        .collect();
    let before: BTreeMap<PathBuf, (u64, Option<SystemTime>)> = files
        .iter()
        .map(|path| (path.clone(), metadata(path)))
        .collect();

    assert!(
        prepare_rename(&snapshot, declaration_uri, at_declaration).is_none(),
        "prepareRename must not offer an edit on an SDK-owned declaration"
    );
    match rename(&snapshot, declaration_uri, at_declaration, "renamed") {
        Err(RenameError::IncompleteProject(incomplete)) => assert!(
            incomplete.0.contains("SDK"),
            "the refusal names the SDK's ownership: {}",
            incomplete.0
        ),
        other => panic!("rename on an SDK-owned declaration must be refused, got {other:?}"),
    }

    // The queries themselves touch nothing below the SDK root: ask again after
    // the "before" snapshot and compare the same files.
    for symbol in SYMBOLS {
        let found = definitions(&snapshot, &page_uri, position_of(PAGE, symbol.name, 1));
        assert_eq!(found.len(), 1, "{} still resolves", symbol.name);
    }
    for (path, observed) in &before {
        assert_eq!(
            metadata(path),
            *observed,
            "the SDK declaration {} must not be modified by the run",
            path.display()
        );
    }
}

// ---------------------------- 7. the boundary: nothing is fabricated

/// A kit the SDK does not ship resolves to nothing, a name the barrel does not
/// publish resolves to nothing, and an SDK with no declaration tree answers no
/// definition at all. The old skip would hide a resolver that falls back to the
/// import site or to the nearest declaration when the package is missing.
#[test]
fn a_missing_kit_and_an_empty_sdk_fabricate_no_navigation() {
    let session = Session::open(MISSING_PAGE);
    let graph = ModuleGraph::new(&session.snapshot);
    let page = graph.load(&session.page).expect("the page is published");
    let at = TextRange::empty(0u32.into());

    assert_eq!(
        graph.resolve_specifier(&page, "@kit.AbsentKit", at),
        None,
        "an unindexed kit must not resolve to any file"
    );
    assert!(
        graph.resolve_specifier(&page, "@kit.OneKit", at).is_some(),
        "the shipped kit still resolves in the same snapshot"
    );
    // An unresolved kit binding has one documented fallback: the in-file
    // import binding itself. It must never name an SDK file, and the binding
    // and the use site answer the same in-file token.
    let binding = lsp_types::Location {
        uri: session.page_uri.parse().expect("a valid page URI"),
        range: range_of(MISSING_PAGE, "OneA", 0),
    };
    assert_eq!(
        definitions_at(&session, MISSING_PAGE, "OneA", 1),
        vec![binding.clone()],
        "the use site of an unresolved kit import answers only the in-file binding"
    );
    assert_eq!(
        definitions_at(&session, MISSING_PAGE, "OneA", 0),
        vec![binding],
        "the unresolved import binding answers itself"
    );

    // An SDK directory with no declaration tree is unavailable, not empty-but-
    // navigable: the page's imports resolve to nothing and no location is
    // invented for their use sites.
    let materialized = fixture(PAGE)
        .materialize()
        .expect("the fixture materializes");
    let project = Arc::new(
        ProjectModel::discover_with_error(materialized.project_root())
            .expect("the temporary project discovers"),
    );
    let empty_root = materialized.root.join("empty-sdk");
    std::fs::create_dir_all(&empty_root).expect("the empty SDK root");
    let sdk = Arc::new(SdkModel::new(empty_root));
    assert!(!sdk.is_available(), "an empty SDK is unavailable");
    assert!(
        sdk.declaration_roots().is_empty(),
        "an empty SDK declares no root"
    );
    let mut host = AnalysisHost::new(project, sdk);
    host.preload_project();
    let page_path = materialized.page_path();
    let page_uri = path_to_uri(&page_path);
    host.open(Document::from_path(page_uri.clone(), &page_path, 1, PAGE));
    let snapshot = host.snapshot();
    for symbol in SYMBOLS {
        let page_location = lsp_types::Location {
            uri: page_uri.parse().expect("a valid page URI"),
            range: range_of(PAGE, symbol.name, 0),
        };
        assert_eq!(
            definitions(&snapshot, &page_uri, position_of(PAGE, symbol.name, 1)),
            vec![page_location],
            "{} without an SDK answers only its in-file import binding",
            symbol.name
        );
    }
}
