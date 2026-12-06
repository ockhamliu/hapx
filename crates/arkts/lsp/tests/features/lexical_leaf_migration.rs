//!  fourth batch: the narrow facade migration of ordinary lexical leaves.
//!
//! The caret's ordinary, non-merged declaration/use leaves are answered from
//! `Semantics::def_at`/`site_of` through the request-level facade session; the
//! unproven shapes (merged groups, parameter slots, container-member reads and
//! the import/qualified/property paths) keep their historical readers. These
//! tests pin the answers before and after that boundary, cover the cross-file
//! and SDK paths that must not move, and record the cost of repeated facade
//! calls against the host binder bundle.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::query::{QueryKind, QueryStat};
use arkts_lsp::analysis::semantics::{Absent, DeclarationSet, PARTIAL_SIGNATURE_SLOT};
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::lsp_projection::to_lsp_range;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, TextPosition, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, range_of};
use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION_REL, DIRECT_PAGE, PAGE_REL, SdkFixture,
};
use arkts_lsp_test_support::snapshot::{single_module_project, snapshot_for};

const ROOT: &str = "/workspace/project";
const URI: &str = "file:///workspace/project/entry/src/main/ets/page.ets";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: "file:///workspace/project".to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "lexical-leaf-migration".to_string(),
    })
}

fn stat(snapshot: &arkts_lsp::analysis::snapshot::AnalysisSnapshot, kind: QueryKind) -> QueryStat {
    snapshot.query_stat(kind)
}

/// Ordinary module/function-scope declarations and uses keep one answer on
/// both axes: `definition` names the declaration, and `def_at` names the same
/// `DefSite` (parameters remain the signature-slot exception).
#[test]
fn ordinary_leaves_take_one_site_from_the_facade() {
    let source = "\
const value = 1;
function compute(scale: number): number {
  const local = value;
  return local * scale;
}
const read = compute(value);
";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("the page is published");
    let doc = snapshot.document(URI).expect("the page document");

    // (`name`, occurrence, declaration occurrence). Parameters are absent:
    // they are the shape the facade answers `Partial(signature-slot)`.
    for (name, occurrence, declaration) in [
        ("value", 0, 0),
        ("value", 1, 0),
        ("value", 2, 0),
        ("local", 0, 0),
        ("local", 1, 0),
        ("compute", 0, 0),
        ("compute", 1, 0),
    ] {
        let expected = range_of(source, name, declaration);
        assert_eq!(
            definition(&snapshot, URI, position_of(source, name, occurrence))
                .map(|location| location.range),
            Some(expected),
            "{name}#{occurrence}: definition names {expected:?}"
        );
        let offset = arkts_lsp_test_support::coords::offset_of(source, name, occurrence);
        let DeclarationSet::One(def) = snapshot.semantics().def_at(
            file,
            TextPosition::new(u32::try_from(offset).expect("fits")),
        ) else {
            panic!("{name}#{occurrence}: an ordinary leaf is one declaration");
        };
        assert_eq!(to_lsp_range(doc, def.site().name_range), expected);
        assert_eq!(snapshot.semantics().site_of(&def), Some(def.site()));
    }

    // A parameter is the unproven shape: `def_at` refuses it, navigation keeps
    // answering the parameter declaration.
    let parameter = range_of(source, "scale", 0);
    for occurrence in [0, 1] {
        let offset = arkts_lsp_test_support::coords::offset_of(source, "scale", occurrence);
        assert_eq!(
            snapshot.semantics().def_at(
                file,
                TextPosition::new(u32::try_from(offset).expect("fits"))
            ),
            DeclarationSet::Absent(Absent::Partial(PARTIAL_SIGNATURE_SLOT)),
            "a parameter is a signature slot"
        );
        assert_eq!(
            definition(&snapshot, URI, position_of(source, "scale", occurrence))
                .map(|location| location.range),
            Some(parameter),
            "navigation still answers the parameter"
        );
    }

    // The feature surfaces over the same leaves: references/rename cover the
    // ordinary declaration and its uses; prepareRename keeps the caret range.
    assert_eq!(
        references(&snapshot, URI, position_of(source, "value", 0), true).len(),
        3,
        "declaration plus the two `value` uses"
    );
    let edit = rename(&snapshot, URI, position_of(source, "value", 1), "renamed")
        .expect("rename succeeds")
        .expect("rename has an edit");
    assert_eq!(
        edit.changes
            .expect("per-document changes")
            .into_values()
            .flatten()
            .count(),
        3
    );
    let prepared = match prepare_rename(&snapshot, URI, position_of(source, "value", 1))
        .expect("prepare succeeds")
    {
        lsp_types::PrepareRenameResponse::Range(prepared)
        | lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: prepared, ..
        } => prepared,
        lsp_types::PrepareRenameResponse::DefaultBehavior { .. } => {
            panic!("the ordinary leaf prepares an exact range")
        }
    };
    assert_eq!(prepared, range_of(source, "value", 1));
}

/// The shapes outside the narrow set keep the historical answers: merged
/// groups, same-scope priority, namespace/class member reads and label jumps.
#[test]
fn unproven_shapes_keep_their_navigation_answers() {
    // Merged `var`: the second declaration token is the group's first site and
    // references/rename keep both declarations.
    let source = "var state = 1;\nvar state = 2;\nfunction read() { return state; }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("published");
    assert_eq!(
        definition(&snapshot, URI, position_of(source, "state", 1)).map(|location| location.range),
        Some(range_of(source, "state", 0))
    );
    assert_eq!(
        references(&snapshot, URI, position_of(source, "state", 1), true).len(),
        3
    );
    let DeclarationSet::One(second) = snapshot.semantics().def_at(
        file,
        TextPosition::new(
            u32::try_from(arkts_lsp_test_support::coords::offset_of(
                source, "state", 1,
            ))
            .expect("fits"),
        ),
    ) else {
        panic!("the second declaration token answers its own site")
    };
    assert_ne!(
        snapshot
            .document(URI)
            .map(|doc| to_lsp_range(doc, second.site().name_range)),
        Some(range_of(source, "state", 0)),
        "the facade keeps per-token identity; navigation keeps the group identity"
    );

    // Parameter beats a same-scope function on both sides.
    let source = "function f(x: number) {\n  function x() { return 2; }\n  return x;\n}\n";
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        definition(&snapshot, URI, position_of(source, "x", 2)).map(|location| location.range),
        Some(range_of(source, "x", 0))
    );

    // A namespace member read is a container read, not a lexical binding.
    let source = "namespace route {\n  const unit = 1;\n  const other = unit;\n}\n";
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        definition(&snapshot, URI, position_of(source, "unit", 1)).map(|location| location.range),
        Some(range_of(source, "unit", 0))
    );

    // A bare class-member read is the document-symbol fallback.
    let source = "class Box { size = 1; read(): number { return size; } }\n";
    let snapshot = snapshot_for(project(), URI, source);
    assert_eq!(
        definition(&snapshot, URI, position_of(source, "size", 1)).map(|location| location.range),
        Some(range_of(source, "size", 0))
    );
}

/// A cross-file import binding keeps the import route (never the ordinary
/// lexical reader): the use and the binding token both name the exported
/// declaration.
#[test]
fn cross_file_import_binding_keeps_its_route() {
    let lib = "export const choice = 1;\n";
    let main = "import { choice } from './lib';\nconst picked = choice;\n";
    let root = Path::new("/n1070/project");
    let source_root = root.join("entry/src/main/ets");
    let lib_uri = path_to_uri(&source_root.join("lib.ets"));
    let main_uri = path_to_uri(&source_root.join("main.ets"));
    let project = single_module_project(
        root,
        &source_root,
        &[],
        SdkVersions::default(),
        "lexical-leaf-cross-file",
    );
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.open(Document::new(&lib_uri, 1, lib));
    host.open(Document::new(&main_uri, 1, main));
    let snapshot = host.snapshot();

    for occurrence in [0, 1] {
        let location = definition(
            &snapshot,
            &main_uri,
            position_of(main, "choice", occurrence),
        )
        .expect("the import binding and its use cross the file boundary");
        assert_eq!(location.uri.as_str(), lib_uri);
    }
    assert_eq!(
        references(&snapshot, &main_uri, position_of(main, "choice", 1), true).len(),
        3,
        "the declaration, the import clause and the use"
    );
}

/// An SDK-bound ambient/member path is not an ordinary lexical leaf; the
/// import route still reaches the SDK declaration.
#[test]
fn sdk_import_still_reaches_the_sdk_declaration() {
    let fixture = SdkFixture::direct_import();
    let io = fixture.mem_io();
    let root = fixture.project_root().to_path_buf();
    let module_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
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
        config_digest: "lexical-leaf-sdk".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.preload_project();
    let page_path = fixture.project_path(PAGE_REL);
    let page_uri = path_to_uri(&page_path);
    host.open(Document::from_path(
        page_uri.clone(),
        &page_path,
        1,
        DIRECT_PAGE,
    ));
    let snapshot = host.snapshot();
    let ability_offset = arkts_lsp_test_support::coords::offset_of_any(DIRECT_PAGE, "total = ", 0)
        + "total = ".len();
    let location = definition(
        &snapshot,
        &page_uri,
        arkts_lsp_test_support::coords::position_at(DIRECT_PAGE, ability_offset),
    )
    .expect("the SDK declaration is reached");
    assert_eq!(
        location.uri.as_str(),
        path_to_uri(&fixture.sdk_path(ABILITY_DECLARATION_REL))
    );
    assert_eq!(
        location.range,
        range_of("export declare const ability: number;\n", "ability", 0)
    );
}

/// Repeated `def_at` calls in one request reuse the host binder bundle: after
/// the first call, the parse/lowering/binder counters only gain hits. The
/// `NamespaceIndex` is a field of that same `SemanticSummary` bundle, so a
/// second call does not rebuild it either.
#[test]
fn repeated_def_at_reuses_the_host_binder_bundle() {
    let source = "const value = 1;\nfunction read(): number { return value; }\n";
    let snapshot = snapshot_for(project(), URI, source);
    let file = snapshot.file_id(URI).expect("published");
    let at = TextPosition::new(
        u32::try_from(arkts_lsp_test_support::coords::offset_of(
            source, "value", 1,
        ))
        .expect("fits"),
    );
    let semantics = snapshot.semantics();

    let first = semantics.def_at(file, at);
    let after_first = (
        stat(&snapshot, QueryKind::Parse),
        stat(&snapshot, QueryKind::ItemTree),
        stat(&snapshot, QueryKind::DefMap),
        stat(&snapshot, QueryKind::SemanticSummary),
    );
    for _ in 0..4 {
        assert_eq!(semantics.def_at(file, at), first, "the answer is stable");
    }
    let after_repeats = (
        stat(&snapshot, QueryKind::Parse),
        stat(&snapshot, QueryKind::ItemTree),
        stat(&snapshot, QueryKind::DefMap),
        stat(&snapshot, QueryKind::SemanticSummary),
    );
    for (before, after) in [
        (after_first.0, after_repeats.0),
        (after_first.1, after_repeats.1),
        (after_first.2, after_repeats.2),
        (after_first.3, after_repeats.3),
    ] {
        assert_eq!(
            after.executions, before.executions,
            "a repeated def_at must not execute the query again"
        );
        assert_eq!(
            after.hits,
            before.hits + 4,
            "each repeated def_at is one resident-bundle hit"
        );
    }
    for first_stat in [after_first.0, after_first.1, after_first.2, after_first.3] {
        assert_eq!(
            first_stat.executions, 1,
            "the first def_at executes each half once"
        );
        assert_eq!(
            first_stat.hits, 0,
            "the first def_at has no resident entry yet"
        );
    }
    assert_eq!(
        after_repeats.3.executions, 1,
        "four more def_at calls execute no second bundle"
    );
    assert_eq!(
        after_repeats.3.hits,
        after_first.3.hits + 4,
        "each repeated def_at is one binder-bundle hit"
    );
}
