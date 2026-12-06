// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The project-wide declaration index and its name query.
//!
//! The fixture is one project module whose source root holds the declarations
//! the contract names: a class with fields and a method with a local, an
//! interface, a function with locals, module `const`/`let`, an enum, a
//! namespace, a second file that declares the same names again, a barrel that
//! re-exports, and an alias import. A dependency package and an SDK declaration
//! are registered only by the tests that search those scopes.
//!
//! # Coverage
//!
//! Success (each supported declaration kind, owner-qualified members, stable
//! order), boundary (same-name declarations in two files, re-export/alias are
//! not declarations, bare locals hidden vs file/qualified forms, Unicode and
//! CRLF ranges, an empty complete answer), failure (budget truncation, a
//! cancelled build, a deadline stop, an incomplete project table, the
//! dependency scope's declared boundary) and invalidation/ownership (a revision
//! move rebuilds, an old snapshot keeps its own answer, one revision builds
//! once).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::{
    ResolvedSymbolTarget, SymbolIndex, SymbolIndexLimits, SymbolIndexStop, SymbolKind,
    SymbolMatchMode, SymbolQuery, SymbolScope, SymbolScopeSet,
};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::check::CancelToken;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

const ROOT: &str = "/ss/project";
const ETS: &str = "/ss/project/entry/src/main/ets";
const MAIN: &str = "/ss/project/entry/src/main/ets/main.ets";
const LIB: &str = "/ss/project/entry/src/main/ets/lib.ets";
const BARREL: &str = "/ss/project/entry/src/main/ets/barrel.ets";
const ALIAS: &str = "/ss/project/entry/src/main/ets/alias.ets";
const UNICODE: &str = "/ss/project/entry/src/main/ets/unicode.ets";
const DEPENDENCY: &str = "/ss/project/entry/oh_modules/demo/Index.ets";
const SDK_FILE: &str = "/ss/sdk/openharmony/ets/api/@ohos.demo.d.ts";

const MAIN_TEXT: &str = "\
export class User {
  name: string = '';
  static MAX_COUNT = 1;
  method(local: number): number {
    const inner = local;
    return inner;
  }
}
export interface Shape { width: number }
export function helper(arg: number): number {
  let UPPER = 1;
  const lower = 2;
  return arg + UPPER + lower;
}
export const TOTAL = 1;
export let MUTABLE = 2;
export type Alias = User;
export const shadowed = 1;
export function shadower(): number {
  const shadowed = 2;
  return shadowed;
}
export enum Color { Red, Green }
namespace Ns { export class Nested { value = 1 } }
export default class Defaulted {}
";
const LIB_TEXT: &str = "\
export class User { other: number = 0 }
export const TOTAL = 3;
";
const BARREL_TEXT: &str = "export { User as Renamed } from './main';\n";
const ALIAS_TEXT: &str =
    "import { User as Person } from './main';\nexport const holder = Person;\n";
const UNICODE_TEXT: &str = "class 用户 {\r\n  名字: string = '';\r\n}\r\n";
const DEPENDENCY_TEXT: &str = "export declare class DependencyWidget {}\n";
const SDK_TEXT: &str = "export declare class SdkWidget {}\n";

fn project(oh_modules: bool) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: if oh_modules {
            "symbol-search-dependency"
        } else {
            "symbol-search"
        }
        .to_string(),
    })
}

fn fixture() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .add_file(BARREL, BARREL_TEXT)
        .add_file(ALIAS, ALIAS_TEXT)
        .add_file(UNICODE, UNICODE_TEXT);
    io
}

fn host_over(io: &Arc<MemLoaderIo>, project: Arc<ProjectModel>, sdk: SdkModel) -> AnalysisHost {
    AnalysisHost::with_loader_io(project, Arc::new(sdk), io.clone())
}

fn preloaded(io: &Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = host_over(io, project(false), SdkModel::empty());
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    assert!(!load.report.truncated, "{:?}", load.report);
    assert!(
        host.project_inputs_complete(),
        "{:?}",
        host.input_completeness()
    );
    host
}

fn project_scopes() -> SymbolScopeSet {
    SymbolScopeSet {
        project: true,
        ..SymbolScopeSet::default()
    }
}

fn query(requested: &str) -> SymbolQuery {
    query_in(requested, project_scopes())
}

fn query_in(requested: &str, scopes: SymbolScopeSet) -> SymbolQuery {
    SymbolQuery {
        requested: requested.to_string(),
        mode: SymbolMatchMode::Exact,
        kinds: Vec::new(),
        file: None,
        module: None,
        owner: None,
        scopes,
        include_locals: false,
    }
}

fn names(index: &SymbolIndex, query: &SymbolQuery) -> Vec<String> {
    index
        .search(query)
        .into_iter()
        .map(|entry| entry.qualified_name)
        .collect()
}

fn kinds(index: &SymbolIndex, requested: &str) -> Vec<&'static str> {
    index
        .search(&query(requested))
        .into_iter()
        .map(|entry| entry.kind.as_str())
        .collect()
}

fn files(index: &SymbolIndex, requested: &str) -> Vec<PathBuf> {
    index
        .search(&query(requested))
        .into_iter()
        .map(|entry| entry.file)
        .collect()
}

#[test]
fn the_project_index_reports_the_supported_declaration_kinds() {
    let io = fixture();
    let host = preloaded(&io);
    let snapshot = host.snapshot();
    let index = snapshot.symbol_index(project_scopes());
    assert!(index.gaps.is_empty(), "{:?}", index.gaps);
    assert!(index.complete());
    assert!(index.inputs.complete);

    // Classes, interfaces, functions, module-level const/let, fields and enum
    // members are all one declaration table.
    let mut all = index
        .search(&SymbolQuery {
            requested: String::new(),
            mode: SymbolMatchMode::Fuzzy,
            ..query("")
        })
        .into_iter();
    assert!(all.any(|entry| entry.qualified_name == "User" && entry.kind.as_str() == "class"));
    assert!(
        all.any(|entry| entry.qualified_name == "Shape" && entry.kind == SymbolKind::Interface)
    );
    assert!(
        all.any(|entry| entry.qualified_name == "helper" && entry.kind == SymbolKind::Function)
    );
    assert!(all.any(|entry| entry.qualified_name == "TOTAL" && entry.kind == SymbolKind::Const));
    assert!(all.any(|entry| entry.qualified_name == "Color.Red" && entry.kind == SymbolKind::EnumMember));
    assert!(
        all.any(|entry| entry.qualified_name == "Ns.Nested" && entry.kind == SymbolKind::Class)
    );
    assert_eq!(
        kinds(&index, "User.MAX_COUNT"),
        vec!["field"],
        "{:?}",
        index.search(&query("User.MAX_COUNT"))
    );

    // `let` is not a constant, whatever its spelling; `const` is one even when
    // its name is lowercase.
    assert_eq!(kinds(&index, "MUTABLE"), vec!["let"]);
    assert_eq!(kinds(&index, "TOTAL"), vec!["const", "const"]);
}

#[test]
fn exact_search_keeps_same_named_declarations_apart_by_file_and_owner() {
    let io = fixture();
    let host = preloaded(&io);
    let index = host.snapshot().symbol_index(project_scopes());

    let users = index.search(&query("User"));
    assert_eq!(users.len(), 2, "{:?}", names(&index, &query("User")));
    let main = users
        .iter()
        .find(|entry| entry.file.as_path() == Path::new(MAIN))
        .expect("main.ets declares User");
    let lib = users
        .iter()
        .find(|entry| entry.file.as_path() == Path::new(LIB))
        .expect("lib.ets declares User");
    assert_eq!(main.module.as_deref(), Some("entry"));
    assert_eq!(main.scope, SymbolScope::Project);
    assert_eq!(main.content_version.len(), 64);
    assert!(
        main.content_version
            .chars()
            .all(|ch| ch.is_ascii_hexdigit())
    );
    assert_ne!(main.content_version, lib.content_version);

    // The owner's declaration relationship resolves the member, not a global
    // textual match: `name` belongs to the main `User`, `other` to lib's.
    assert_eq!(names(&index, &query("User.name")), vec!["User.name"]);
    assert_eq!(names(&index, &query("User.other")), vec!["User.other"]);
    assert_eq!(files(&index, "User.other"), vec![PathBuf::from(LIB)]);
    assert!(names(&index, &query("User.missing")).is_empty());
}

#[test]
fn re_exports_and_aliases_declare_nothing_of_their_own() {
    let io = fixture();
    let host = preloaded(&io);
    let index = host.snapshot().symbol_index(project_scopes());

    // `export { User as Renamed } from './main'` publishes a name; it does not
    // declare one, so the declaration site stays main.ets and the barrel is not
    // reported twice.
    assert!(names(&index, &query("Renamed")).is_empty());
    assert!(
        files(&index, "User")
            .iter()
            .all(|file| file != &PathBuf::from(BARREL))
    );
    // `import { User as Person }` binds a name, not a declaration.
    assert!(names(&index, &query("Person")).is_empty());
}

#[test]
fn a_shadowed_local_never_replaces_the_module_declaration() {
    let io = fixture();
    let host = preloaded(&io);
    let index = host.snapshot().symbol_index(project_scopes());

    let module = index.search(&query("shadowed"));
    assert_eq!(module.len(), 1, "{:?}", names(&index, &query("shadowed")));
    assert_eq!(module[0].file, PathBuf::from(MAIN));
    assert!(!module[0].local);
    assert_eq!(module[0].kind, SymbolKind::Const);

    let local = index.search(&query("shadower.shadowed"));
    assert_eq!(local.len(), 1);
    assert!(local[0].local);
    assert_eq!(local[0].owner.as_deref(), Some("shadower"));
}

#[test]
fn locals_need_a_file_or_owner_qualifier() {
    let io = fixture();
    let host = preloaded(&io);
    let index = host.snapshot().symbol_index(project_scopes());

    // A bare project-wide query never mixes a function's local into the answer.
    assert!(names(&index, &query("inner")).is_empty());
    assert!(names(&index, &query("UPPER")).is_empty());

    // The owning function qualifies it.
    assert_eq!(names(&index, &query("helper.UPPER")), vec!["helper.UPPER"]);
    assert_eq!(
        names(&index, &query("User.method.inner")),
        vec!["User.method.inner"]
    );
    let local = index.search(&query("User.method.inner")).remove(0);
    assert!(local.local);
    assert_eq!(local.owner.as_deref(), Some("User.method"));
    assert_eq!(local.kind, SymbolKind::Const);

    // A file qualifier is the other accepted form.
    let mut by_file = query("inner");
    by_file.file = Some(PathBuf::from(MAIN));
    by_file.include_locals = true;
    assert_eq!(names(&index, &by_file), vec!["User.method.inner"]);

    // A different file does not borrow it.
    by_file.file = Some(PathBuf::from(LIB));
    assert!(names(&index, &by_file).is_empty());
}

#[test]
fn filters_and_fuzzy_mode_are_explicit() {
    let io = fixture();
    let host = preloaded(&io);
    let index = host.snapshot().symbol_index(project_scopes());

    let mut only_const = query("TOTAL");
    only_const.kinds = vec![SymbolKind::Const];
    assert_eq!(index.search(&only_const).len(), 2);

    let mut only_class = query("TOTAL");
    only_class.kinds = vec![SymbolKind::Class];
    assert!(index.search(&only_class).is_empty());

    let mut module_filter = query("User");
    module_filter.module = Some("entry".to_string());
    assert_eq!(index.search(&module_filter).len(), 2);
    module_filter.module = Some("other".to_string());
    assert!(index.search(&module_filter).is_empty());

    // Exact is case-sensitive; fuzzy is the explicit case-insensitive option.
    assert!(index.search(&query("user")).is_empty());
    let fuzzy = SymbolQuery {
        mode: SymbolMatchMode::Fuzzy,
        ..query("shape")
    };
    assert_eq!(names(&index, &fuzzy), vec!["Shape", "Shape.width"]);
    let fuzzy = SymbolQuery {
        mode: SymbolMatchMode::Fuzzy,
        ..query("user.n")
    };
    assert_eq!(names(&index, &fuzzy), vec!["User.name"]);
}

#[test]
fn unicode_and_crlf_ranges_are_one_based_scalar_positions() {
    let io = fixture();
    let host = preloaded(&io);
    let index = host.snapshot().symbol_index(project_scopes());

    let entry = index.search(&query("用户")).remove(0);
    assert_eq!(entry.range.start.line, 1);
    assert_eq!(entry.range.start.column, 1);
    assert_eq!(entry.selection_range.start.line, 1);
    assert_eq!(entry.selection_range.start.column, 7);
    let member = index.search(&query("用户.名字")).remove(0);
    assert_eq!(member.range.start.line, 2);
    assert_eq!(member.selection_range.start.column, 3);
}

#[test]
fn an_empty_complete_answer_is_distinguishable_from_an_unproven_one() {
    let io = fixture();
    let host = preloaded(&io);
    let snapshot = host.snapshot();
    let index = snapshot.symbol_index(project_scopes());
    assert!(index.search(&query("NoSuchSymbol")).is_empty());
    assert!(index.complete(), "{:?}", index.gaps);

    // A truncated budget makes the empty answer incomplete, with the reason.
    let mut limited = host_over(&fixture(), project(false), SdkModel::empty());
    let load = limited.preload_project();
    assert!(load.report.failures.is_empty());
    let snapshot = limited.snapshot();
    let truncated = snapshot.symbol_index_with(
        project_scopes(),
        SymbolIndexLimits {
            max_files: 1,
            max_symbols: usize::MAX,
        },
        None,
    );
    assert!(truncated.truncated);
    assert!(!truncated.complete());
    assert!(
        truncated
            .gaps
            .iter()
            .any(|gap| gap.code == "index-budget-files")
    );
}

#[test]
fn a_cancelled_or_deadlined_build_is_not_cached() {
    let io = fixture();
    let host = preloaded(&io);
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let snapshot = host.snapshot().with_cancellation(cancelled);
    let stopped = snapshot.symbol_index(project_scopes());
    assert_eq!(stopped.stop, Some(SymbolIndexStop::Cancelled));
    assert!(!stopped.complete());

    let fresh = host.snapshot();
    let complete = fresh.symbol_index(project_scopes());
    assert_eq!(complete.stop, None);
    assert!(complete.complete());
    assert!(
        !Arc::ptr_eq(&stopped, &complete),
        "the stopped build was not cached"
    );

    // A different limit shape forces a build; the already-due deadline stops
    // it before the first candidate.
    let timed = fresh.symbol_index_with(
        project_scopes(),
        SymbolIndexLimits {
            max_files: SymbolIndexLimits::default().max_files + 1,
            ..SymbolIndexLimits::default()
        },
        Some(Instant::now()),
    );
    assert_eq!(timed.stop, Some(SymbolIndexStop::Timeout));
}

#[test]
fn a_revision_move_rebuilds_and_an_old_snapshot_keeps_its_own_answer() {
    let io = fixture();
    let mut host = preloaded(&io);
    let before = host.snapshot().symbol_index(project_scopes());
    assert!(names(&before, &query("AddedLater")).is_empty());

    host.open(Document::from_path(
        path_to_uri(Path::new(MAIN)),
        Path::new(MAIN),
        1,
        format!("{MAIN_TEXT}export class AddedLater {{}}\n"),
    ));
    let after = host.snapshot().symbol_index(project_scopes());
    assert_eq!(names(&after, &query("AddedLater")), vec!["AddedLater"]);
    assert!(names(&before, &query("AddedLater")).is_empty());
    assert!(
        !Arc::ptr_eq(&before, &after),
        "a revision move must rebuild the index"
    );
}

#[test]
fn one_revision_builds_the_index_once_across_snapshots() {
    let io = fixture();
    let host = preloaded(&io);
    let snapshot = host.snapshot();
    let first = snapshot.symbol_index(project_scopes());
    let second = snapshot.symbol_index(project_scopes());
    assert!(Arc::ptr_eq(&first, &second));
    // A second snapshot of the same revision reads the same host-owned cell.
    let third = host.snapshot().symbol_index(project_scopes());
    assert!(Arc::ptr_eq(&first, &third));
}

#[test]
fn closing_an_overlay_invalidates_the_index() {
    let io = fixture();
    let mut host = preloaded(&io);
    let overlay = "/ss/project/entry/src/main/ets/overlay.ets";
    host.open(Document::from_path(
        path_to_uri(Path::new(overlay)),
        Path::new(overlay),
        1,
        "export class OverlayOnly {}\n",
    ));
    let before = host.snapshot().symbol_index(project_scopes());
    assert_eq!(names(&before, &query("OverlayOnly")), vec!["OverlayOnly"]);

    host.close(&path_to_uri(Path::new(overlay)));
    let after = host.snapshot().symbol_index(project_scopes());
    assert!(names(&after, &query("OverlayOnly")).is_empty());
    assert!(!Arc::ptr_eq(&before, &after));
}

#[test]
fn the_dependency_scope_enumerates_installed_packages() {
    let io = fixture();
    io.add_file(DEPENDENCY, DEPENDENCY_TEXT);
    let mut host = host_over(&io, project(true), SdkModel::empty());
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    let snapshot = host.snapshot();
    let scopes = SymbolScopeSet {
        dependency: true,
        ..SymbolScopeSet::default()
    };
    let index = snapshot.symbol_index(scopes);
    assert_eq!(
        index
            .search(&query_in("DependencyWidget", scopes))
            .into_iter()
            .map(|entry| entry.file)
            .collect::<Vec<_>>(),
        vec![PathBuf::from(DEPENDENCY)]
    );
    assert!(index.complete(), "{:?}", index.gaps);
}

#[test]
fn a_symbol_budget_is_a_gap_not_an_empty_project() {
    let io = fixture();
    let host = preloaded(&io);
    let snapshot = host.snapshot();
    let index = snapshot.symbol_index_with(
        project_scopes(),
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 1,
        },
        None,
    );
    assert!(index.truncated);
    assert!(!index.complete());
    assert!(
        index
            .gaps
            .iter()
            .any(|gap| gap.code == "index-budget-symbols")
    );
}

#[test]
fn a_symbol_budget_hit_inside_the_last_file_is_a_gap() {
    // The reviewer's repro: one file, more declarations than the symbol budget.
    // The cut happens *inside* the last candidate, so no later file boundary
    // can notice it; the walk itself must report the skipped declaration.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, "export const alpha = 1;\nexport const beta = 2;\n");
    let host = preloaded(&io);
    let snapshot = host.snapshot();
    let index = snapshot.symbol_index_with(
        project_scopes(),
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 1,
        },
        None,
    );
    assert_eq!(
        index.entries.len(),
        1,
        "{:?}",
        names(&index, &query("alpha"))
    );
    assert!(index.truncated);
    assert!(!index.complete());
    assert!(
        index
            .gaps
            .iter()
            .any(|gap| gap.code == "index-budget-symbols"),
        "{:?}",
        index.gaps
    );
    assert!(names(&index, &query("beta")).is_empty());
    assert_eq!(names(&index, &query("alpha")), vec!["alpha"]);

    // The boundary: a budget that exactly fits the file loses nothing.
    let exact = snapshot.symbol_index_with(
        project_scopes(),
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 2,
        },
        None,
    );
    assert_eq!(exact.entries.len(), 2);
    assert!(!exact.truncated);
    assert!(exact.complete(), "{:?}", exact.gaps);
}

#[test]
fn an_unreadable_dependency_directory_is_a_gap() {
    let io = fixture();
    io.add_file(DEPENDENCY, DEPENDENCY_TEXT)
        .fail("/ss/project/entry/oh_modules/demo", "permission denied");
    let mut host = host_over(&io, project(true), SdkModel::empty());
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    let snapshot = host.snapshot();
    let scopes = SymbolScopeSet {
        dependency: true,
        ..SymbolScopeSet::default()
    };
    let index = snapshot.symbol_index(scopes);
    assert!(!index.complete());
    assert!(
        index
            .gaps
            .iter()
            .any(|gap| gap.code == "dependency-dir-unreadable"),
        "{:?}",
        index.gaps
    );
}

#[test]
fn the_sdk_scope_reads_the_declaration_surface() {
    let io = fixture();
    io.add_file(SDK_FILE, SDK_TEXT);
    let sdk = SdkModel::load(io.as_ref(), PathBuf::from("/ss/sdk"));
    assert!(sdk.is_available(), "{:?}", sdk.incomplete_roots());
    let mut host = host_over(&io, project(false), sdk.clone());
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "{:?}", load.report);
    let snapshot = host.snapshot();
    let scopes = SymbolScopeSet {
        sdk: true,
        ..SymbolScopeSet::default()
    };
    let index = snapshot.symbol_index(scopes);
    assert_eq!(
        index
            .search(&query_in("SdkWidget", scopes))
            .into_iter()
            .map(|entry| entry.file)
            .collect::<Vec<_>>(),
        vec![PathBuf::from(SDK_FILE)]
    );
    let sdk_kind = index.search(&query_in("SdkWidget", scopes)).remove(0).kind;
    assert_eq!(sdk_kind, SymbolKind::Class);
    assert!(index.complete(), "{:?}", index.gaps);

    // Asking for the SDK when none is loaded is incomplete, never an empty
    // complete claim.
    let bare = fixture();
    let mut empty_host = host_over(&bare, project(false), SdkModel::empty());
    let _ = empty_host.preload_project();
    let empty = empty_host.snapshot().symbol_index(scopes);
    assert!(empty.gaps.iter().any(|gap| gap.code == "sdk-not-loaded"));
    assert!(!empty.complete());
}

#[test]
fn an_incomplete_project_table_is_a_gap_not_an_empty_project() {
    let io = fixture();
    let mut host = host_over(&io, project(false), SdkModel::empty()).with_load_budget(LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    });
    // A budget that cannot enumerate the fixture leaves the table incomplete.
    host.begin_project_build();
    let load = host.run_project_build();
    assert!(load.report.truncated || !host.project_inputs_complete());
    let snapshot = host.snapshot();
    let index = snapshot.symbol_index(project_scopes());
    assert!(!index.complete());
    assert!(
        index
            .gaps
            .iter()
            .any(|gap| gap.code == "project-inputs-incomplete")
    );
}

// ------------------------------------------------- name target resolution

#[test]
fn name_target_resolution_classifies_without_picking_a_candidate() {
    let io = fixture();
    let host = preloaded(&io);
    let snapshot = host.snapshot();

    let unique = ResolvedSymbolTarget::resolve(
        &snapshot,
        &query("User.name"),
        SymbolIndexLimits::default(),
        None,
    );
    assert_eq!(unique.revision, snapshot.revision);
    assert!(unique.index.complete(), "{:?}", unique.index.gaps);
    assert_eq!(unique.matches.len(), 1);
    assert_eq!(
        unique.unique().map(|entry| entry.qualified_name.as_str()),
        Some("User.name")
    );

    let ambiguous = ResolvedSymbolTarget::resolve(
        &snapshot,
        &query("User"),
        SymbolIndexLimits::default(),
        None,
    );
    assert!(ambiguous.index.complete());
    assert_eq!(ambiguous.matches.len(), 2);
    assert!(ambiguous.unique().is_none());

    let empty = ResolvedSymbolTarget::resolve(
        &snapshot,
        &query("NoSuchDeclaration"),
        SymbolIndexLimits::default(),
        None,
    );
    assert!(empty.matches.is_empty());
    assert!(empty.unique().is_none());

    // The owner and kind filters narrow the same index; neither is a second
    // name rule.
    let mut owned = query("name");
    owned.owner = Some("User".to_owned());
    let owned =
        ResolvedSymbolTarget::resolve(&snapshot, &owned, SymbolIndexLimits::default(), None);
    assert_eq!(
        owned.unique().map(|entry| entry.qualified_name.as_str()),
        Some("User.name")
    );

    let mut field = query("MAX_COUNT");
    field.kinds = vec![SymbolKind::Field];
    let field =
        ResolvedSymbolTarget::resolve(&snapshot, &field, SymbolIndexLimits::default(), None);
    assert_eq!(
        field.unique().map(|entry| entry.qualified_name.as_str()),
        Some("User.MAX_COUNT")
    );

    let mut wrong_kind = query("MAX_COUNT");
    wrong_kind.kinds = vec![SymbolKind::Class];
    let wrong_kind =
        ResolvedSymbolTarget::resolve(&snapshot, &wrong_kind, SymbolIndexLimits::default(), None);
    assert!(wrong_kind.matches.is_empty());
    assert!(wrong_kind.index.complete());
}

#[test]
fn name_target_resolution_is_incomplete_or_stopped_instead_of_partial() {
    let io = fixture();
    let host = preloaded(&io);
    let snapshot = host.snapshot();

    let limited = ResolvedSymbolTarget::resolve(
        &snapshot,
        &query("User"),
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 1,
        },
        None,
    );
    assert!(!limited.index.complete());
    assert!(limited.unique().is_none());
    assert!(
        limited
            .index
            .gaps
            .iter()
            .any(|gap| gap.code == "index-budget-symbols"),
        "{:?}",
        limited.index.gaps
    );

    let cancelled_token = CancelToken::new();
    cancelled_token.cancel();
    let cancelled_snapshot = host.snapshot().with_cancellation(cancelled_token);
    let cancelled = ResolvedSymbolTarget::resolve(
        &cancelled_snapshot,
        &query("User"),
        SymbolIndexLimits::default(),
        None,
    );
    assert_eq!(cancelled.index.stop, Some(SymbolIndexStop::Cancelled));
    assert!(cancelled.unique().is_none());

    let timed = ResolvedSymbolTarget::resolve(
        &snapshot,
        &query("User"),
        SymbolIndexLimits::default(),
        Some(Instant::now()),
    );
    assert_eq!(timed.index.stop, Some(SymbolIndexStop::Timeout));
    assert!(timed.unique().is_none());
}

#[test]
fn name_target_resolution_moves_with_the_snapshot_revision() {
    let io = fixture();
    let mut host = preloaded(&io);
    let before = host.snapshot();
    let before_target = ResolvedSymbolTarget::resolve(
        &before,
        &query("AddedLater"),
        SymbolIndexLimits::default(),
        None,
    );
    assert!(before_target.matches.is_empty());
    assert!(before_target.unique().is_none());

    host.open(Document::from_path(
        path_to_uri(Path::new(MAIN)),
        Path::new(MAIN),
        1,
        format!("{MAIN_TEXT}export class AddedLater {{}}\n"),
    ));
    let after = host.snapshot();
    assert_ne!(after.revision, before.revision);
    let after_target = ResolvedSymbolTarget::resolve(
        &after,
        &query("AddedLater"),
        SymbolIndexLimits::default(),
        None,
    );
    assert_eq!(after_target.revision, after.revision);
    assert_eq!(
        after_target
            .unique()
            .map(|entry| entry.qualified_name.as_str()),
        Some("AddedLater")
    );
    // The old snapshot keeps its own answer; a consumer that moved revision
    // must re-resolve instead of reusing the old identity.
    let stale = ResolvedSymbolTarget::resolve(
        &before,
        &query("AddedLater"),
        SymbolIndexLimits::default(),
        None,
    );
    assert!(stale.matches.is_empty());
    assert_ne!(stale.revision, after_target.revision);
}

#[test]
fn name_target_resolution_rejects_a_single_match_from_an_incomplete_index() {
    // One file, two declarations, a one-symbol budget: the first declaration is
    // indexed and the second is a reported skip, so the index holds exactly one
    // match while it cannot prove completeness. `unique()` must still refuse
    // it; a predicate without the completeness gate would return `Some` here
    // and the standalone resolver would query a partial index.
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, "export const alpha = 1;\nexport const beta = 2;\n");
    let host = preloaded(&io);
    let snapshot = host.snapshot();
    let resolution = ResolvedSymbolTarget::resolve(
        &snapshot,
        &query("alpha"),
        SymbolIndexLimits {
            max_files: usize::MAX,
            max_symbols: 1,
        },
        None,
    );
    assert_eq!(resolution.matches.len(), 1, "{:?}", resolution.matches);
    assert!(!resolution.index.complete());
    assert!(
        resolution
            .index
            .gaps
            .iter()
            .any(|gap| gap.code == "index-budget-symbols"),
        "{:?}",
        resolution.index.gaps
    );
    assert!(resolution.unique().is_none());
}
