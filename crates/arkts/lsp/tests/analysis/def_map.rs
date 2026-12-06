//! DefMap lowering (gap plan task N3, ra-architecture §3.3): the CST →
//! ItemTree → DefMap contract.
//!
//! Coverage per task N3's scenario list:
//! * success — three-space isolation (value/type/namespace), import/export
//!   alias resolution in both directions, the legal declaration-merging
//!   subset (function overloads, interface/interface, interface/class,
//!   namespace/namespace, function/namespace), cross-file binding resolved
//!   through the DefMap agreeing with the N1 module-graph result, function
//!   body scopes linked to ItemTree ids;
//! * boundary — same-space duplicates are conflicts, the summary is stable
//!   under body-only edits and changes under signature edits (the N4
//!   invalidation contract);
//! * failure — circular imports resolve through the cycle guard without
//!   recursion blowing up; malformed clauses keep their visible bindings.

use std::sync::Arc;

use arkts_lsp::analysis::def_map::{DefMap, Space};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::item_tree::{ItemTree, LocalId, SymbolSpaces};
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::scope::ScopeKind;
use arkts_lsp::features::definition::definition;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ItemKind, ParseConfig, parse_with_config};
use arkts_lsp::text::path_to_uri;

// ---------------------------------------------------------------- helpers

fn item_tree(source: &str) -> ItemTree {
    let parsed = parse_with_config(source, ParseConfig::arkts());
    ItemTree::lower(&parsed)
}

fn def_map(source: &str) -> DefMap {
    DefMap::lower(&item_tree(source))
}

fn local_id(tree: &ItemTree, name: &str) -> LocalId {
    tree.find_by_name(name)
        .unwrap_or_else(|| panic!("no declaration named {name} in {tree:?}"))
        .id
}

/// A temporary single-module project; every file is written to disk and
/// opened, so the snapshot holds the whole fixture (the cross-file
/// navigation convention, kept hermetic via a tempdir).
struct Project {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.clone(),
                source_root: root.clone(),
                language: arkts_lsp::text::LanguageKind::ArkTs,
                dependencies: Default::default(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "def-map".to_string(),
        });
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        for (rel, text) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create fixture dir");
            }
            std::fs::write(&path, text).expect("write fixture file");
            let uri = path_to_uri(&path);
            host.open(arkts_lsp::text::Document::from_path(
                uri,
                &path,
                1,
                (*text).to_string(),
            ));
        }
        Project { _temp: temp, host }
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self._temp.path().join(rel)
    }
}

// ------------------------------------------------------------ item tree

#[test]
fn lowering_comes_from_the_cst_with_stable_ids_and_source_map() {
    let source = "export function area(x: number) { return x; }\nconst scale = 2;\n";
    let tree = item_tree(source);
    assert_eq!(tree.items.len(), 2);
    assert_eq!(tree.items[0].name.as_deref(), Some("area"));
    assert_eq!(tree.items[0].id.index(), 0);
    assert_eq!(tree.items[1].name.as_deref(), Some("scale"));
    assert_eq!(tree.items[1].id.index(), 1);

    // The signature is the span up to the body; the body is not lowered.
    let area = &tree.items[0];
    assert_eq!(
        area.signature.as_deref(),
        Some("export function area ( x : number )"),
        "signature text is token-joined and body-free"
    );
    assert_eq!(
        tree.items[1].signature.as_deref(),
        Some("const scale = 2 ;")
    );

    // Source map: id → ranges and name range → id round-trip.
    let by_id = tree.get(area.id).expect("entry by id");
    assert_eq!(by_id.name_range, area.name_range);
    let by_name = tree.item_at_name(area.name_range).expect("entry by name");
    assert_eq!(by_name.id, area.id);
    let containing = tree
        .item_containing(area.name_range)
        .expect("entry by span");
    assert_eq!(containing.id, area.id);
    assert!(area.signature_range().end() < area.range.end());
}

#[test]
fn default_export_and_nameless_entries_match_the_outline_contract() {
    let tree = item_tree("export default function greet() {}\nexport default class {}\n");
    assert_eq!(tree.exports.len(), 2);
    assert!(tree.exports.iter().all(|entry| entry.exported == "default"));
    let greet = match &tree.exports[0].source {
        arkts_lsp::analysis::item_tree::ExportSource::Local(id) => tree.get(*id).expect("greet"),
        other => panic!("expected a local default, got {other:?}"),
    };
    assert_eq!(greet.name.as_deref(), Some("greet"));
    // The anonymous class keeps a nameless entry under `default`.
    assert!(tree.exports[1].exported == "default");
}

#[test]
fn export_list_may_reference_later_declarations() {
    // The clause tables are built after the declaration pass, so an export
    // list may name a declaration that appears later in the file.
    let tree = item_tree("export { helper };\nfunction helper() {}\n");
    assert_eq!(tree.exports.len(), 1);
    assert_eq!(tree.exports[0].exported, "helper");
    assert!(matches!(
        tree.exports[0].source,
        arkts_lsp::analysis::item_tree::ExportSource::Local(_)
    ));
    let helper = local_id(&tree, "helper");
    assert!(
        tree.exported_names(helper).contains(&"helper"),
        "the later declaration is exported"
    );
}

#[test]
fn bare_default_export_statement_keeps_the_nameless_entry() {
    // `export default <statement>`: the parser bumps the export prefix, so
    // the statement node arrives without it and the default binding lands
    // on the statement span (the pending-export contract).
    let tree = item_tree("export default 42;\n");
    assert_eq!(tree.exports.len(), 1);
    assert_eq!(tree.exports[0].exported, "default");
    assert!(tree.items.iter().all(
        |item| item.name.is_none() && item.kind == arkts_lsp::syntax::ast::ItemKind::Statement
    ));
}

#[test]
fn spaces_are_classified_per_declaration_kind() {
    let tree = item_tree(
        "function f() {}\nconst v = 1;\nclass C {}\ninterface I {}\nenum E { A }\n\
         type T = number;\nnamespace N {}\n",
    );
    let spaces_of = |name: &str| {
        tree.find_by_name(name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .spaces
    };
    assert!(spaces_of("f").contains(SymbolSpaces::VALUE));
    assert!(!spaces_of("f").contains(SymbolSpaces::TYPE));
    assert!(spaces_of("v").contains(SymbolSpaces::VALUE));
    assert!(spaces_of("C").contains(SymbolSpaces::VALUE | SymbolSpaces::TYPE));
    assert!(spaces_of("I").contains(SymbolSpaces::TYPE));
    assert!(
        spaces_of("E").contains(SymbolSpaces::VALUE | SymbolSpaces::TYPE | SymbolSpaces::NAMESPACE)
    );
    assert!(spaces_of("T").contains(SymbolSpaces::TYPE));
    assert!(spaces_of("N").contains(SymbolSpaces::NAMESPACE));
}

// -------------------------------------------------------------- def map

#[test]
fn three_spaces_isolate_same_name_declarations() {
    let map =
        def_map("interface Widget {}\nconst Widget = 1;\ntype Mode = 1;\nfunction Mode() {}\n");
    let value_widget = map.lookup(Space::Value, "Widget").expect("value space");
    let type_widget = map.lookup(Space::Type, "Widget").expect("type space");
    assert_eq!(value_widget.len(), 1);
    assert_eq!(type_widget.len(), 1);
    assert_ne!(value_widget[0], type_widget[0], "distinct declarations");
    assert!(map.lookup(Space::Namespace, "Widget").is_none());

    let type_mode = map.lookup(Space::Type, "Mode").expect("type Mode");
    let value_mode = map.lookup(Space::Value, "Mode").expect("value Mode");
    assert_ne!(type_mode[0], value_mode[0]);
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
}

#[test]
fn same_space_duplicates_conflict_and_keep_the_first_group() {
    let source = "const a = 1;\nlet a = 2;\n";
    let tree = item_tree(source);
    let map = def_map(source);
    let group = map.lookup(Space::Value, "a").expect("first binding wins");
    assert_eq!(group, &[local_id(&tree, "a")]);
    let conflicts = map.conflicts();
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert_eq!(conflicts[0].name, "a");
    assert_eq!(conflicts[0].space, Space::Value);
    assert_eq!(
        conflicts[0].id, tree.items[1].id,
        "later declaration flagged"
    );
}

#[test]
fn function_overloads_merge_in_value_space() {
    let source = "function f(x: number): number { return x; }\nfunction f(x: string): string { return x; }\n";
    let tree = item_tree(source);
    let map = def_map(source);
    let group = map.lookup(Space::Value, "f").expect("merged overloads");
    assert_eq!(group.len(), 2);
    assert_eq!(group[0], local_id(&tree, "f"));
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
}

#[test]
fn legal_type_space_merging_and_namespace_merging() {
    let source = "interface A { x: number }\nclass A {}\ninterface B {}\ninterface B {}\n\
                  namespace N { const a = 1; }\nnamespace N { const b = 2; }\n";
    let tree = item_tree(source);
    let map = def_map(source);

    // interface + class share the type space; only the class is a value.
    let type_group = map.lookup(Space::Type, "A").expect("merged type");
    assert_eq!(type_group.len(), 2);
    assert_eq!(
        type_group,
        tree.items
            .iter()
            .filter(|item| item.name.as_deref() == Some("A"))
            .map(|item| item.id)
            .collect::<Vec<_>>()
            .as_slice()
    );
    let value_group = map.lookup(Space::Value, "A").expect("class value");
    assert_eq!(value_group.len(), 1);

    // interface + interface merge; namespace + namespace merge.
    assert_eq!(map.lookup(Space::Type, "B").expect("merged B").len(), 2);
    assert_eq!(
        map.lookup(Space::Namespace, "N").expect("merged N").len(),
        2
    );
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());

    // Aliases never merge: two type aliases with one name conflict.
    let alias_source = "type T = number;\ntype T = string;\n";
    let alias_tree = item_tree(alias_source);
    let alias_map = def_map(alias_source);
    assert_eq!(alias_map.conflicts().len(), 1);
    assert_eq!(
        alias_map.lookup(Space::Type, "T").expect("first wins"),
        &[local_id(&alias_tree, "T")]
    );
}

#[test]
fn function_and_namespace_names_merge_across_spaces() {
    let source = "function f(): void {}\nnamespace f { const inner = 1; }\n";
    let tree = item_tree(source);
    let map = def_map(source);
    let value_group = map.lookup(Space::Value, "f").expect("function + namespace");
    assert_eq!(value_group.len(), 2);
    assert_eq!(
        map.lookup(Space::Namespace, "f").expect("namespace space"),
        &[tree.items[1].id]
    );
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
}

// ------------------------------------------ reference merging probes (N3)

// Each test below records one shape probed against DevEco 26.0.0.821
// (customized TypeScript 4.9.5, ETS, ESNext): the reference diagnostics are
// quoted in the test body, and the assertion is the DefMap rule the probe
// justifies. `export =` is parsed as a first-class `ExportAssignment` (see
// `tests/resolution/export_assignment.rs`); it declares no name, so it is locked here as
// "no binding, no conflict, no export entry", not as a merging rule.

#[test]
fn struct_merges_with_interface_and_namespace_per_reference_probe() {
    // Probe: `struct S` + `interface S` -> silent; `struct S` + `namespace S`
    // -> silent in both orders.
    let source = "struct S { value: number }\ninterface S { x: number }\n";
    let map = def_map(source);
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
    assert_eq!(map.lookup(Space::Type, "S").expect("type group").len(), 2);
    assert_eq!(map.lookup(Space::Value, "S").expect("value group").len(), 1);

    for source in [
        "struct S { value: number }\nnamespace S { export const a = 1; }\n",
        "namespace S { export const a = 1; }\nstruct S { value: number }\n",
    ] {
        let map = def_map(source);
        assert!(
            map.conflicts().is_empty(),
            "{source}: {:?}",
            map.conflicts()
        );
        assert_eq!(
            map.lookup(Space::Value, "S").expect("value group").len(),
            2,
            "{source}"
        );
        assert_eq!(
            map.lookup(Space::Namespace, "S")
                .expect("namespace group")
                .len(),
            1,
            "{source}"
        );
    }
}

#[test]
fn enum_enum_merging_matches_the_reference_probe() {
    // Probe: `enum E { A = 1 }` + `enum E { B = 2 }` -> silent (the TS 2432
    // initializer rule is a member-level constraint, not a merge rejection).
    let map = def_map("enum E { A = 1 }\nenum E { B = 2 }\n");
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
    let tree = item_tree("enum E { A = 1 }\nenum E { B = 2 }\n");
    let ids: Vec<LocalId> = tree.items.iter().map(|item| item.id).collect();
    assert_eq!(
        map.lookup(Space::Value, "E").expect("value"),
        ids.as_slice()
    );
    assert_eq!(map.lookup(Space::Type, "E").expect("type").len(), 2);
    assert_eq!(
        map.lookup(Space::Namespace, "E").expect("namespace").len(),
        2
    );
}

#[test]
fn namespace_var_duplicate_stays_a_conflict_per_reference_probe() {
    // Probe: `namespace N` + `var N` -> TS 2300 "Duplicate identifier 'N'"
    // in both orders (and 2451 for `let`/`const`).
    for source in [
        "namespace N { export const a = 1; }\nvar N = 1;\n",
        "var N = 1;\nnamespace N { export const a = 1; }\n",
    ] {
        let map = def_map(source);
        assert_eq!(map.conflicts().len(), 1, "{source}: {:?}", map.conflicts());
        assert_eq!(map.conflicts()[0].space, Space::Value, "{source}");
    }
}

#[test]
fn function_var_duplicate_conflicts_per_reference_probe() {
    // Probe: `function f` + `var f` -> TS 2300 in both orders; unlike
    // standard TypeScript, DevEco does not merge the pair.
    for source in [
        "function f(): void {}\nvar f = 1;\n",
        "var f = 1;\nfunction f(): void {}\n",
    ] {
        let map = def_map(source);
        assert_eq!(map.conflicts().len(), 1, "{source}: {:?}", map.conflicts());
        assert_eq!(map.conflicts()[0].space, Space::Value, "{source}");
    }
}

#[test]
fn namespace_before_function_or_class_conflicts_per_reference_probe() {
    // Probe: `function N` + `namespace N` and `class C` + `namespace C` are
    // silent; the reversed orders are TS 2434.
    let legal = def_map("function N(): void {}\nnamespace N { export const a = 1; }\n");
    assert!(legal.conflicts().is_empty(), "{:?}", legal.conflicts());
    let illegal = def_map("namespace N { export const a = 1; }\nfunction N(): void {}\n");
    assert_eq!(illegal.conflicts().len(), 1, "{:?}", illegal.conflicts());

    let class_legal = def_map("class C {}\nnamespace C { export const a = 1; }\n");
    assert!(
        class_legal.conflicts().is_empty(),
        "{:?}",
        class_legal.conflicts()
    );
    let class_illegal = def_map("namespace C { export const a = 1; }\nclass C {}\n");
    assert_eq!(
        class_illegal.conflicts().len(),
        1,
        "{:?}",
        class_illegal.conflicts()
    );
}

#[test]
fn export_assignment_declares_no_binding_and_keeps_siblings() {
    // Reference probe (DevEco 26.0.0.821, customized TypeScript 4.9.5, ETS,
    // parse-only): `export = <expr>;` parses as a first-class
    // `ExportAssignment` with zero parse diagnostics; the ESNext checker
    // then reports TS 1203. It declares no name, so it never participates in
    // merging — and it is not an anonymous default export either, so the
    // module's named export table stays empty.
    let source = "const before = 1;\nexport = before;\nconst after = 2;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    assert_eq!(
        parsed.module.items[1].kind,
        ItemKind::ExportAssignment,
        "the assignment is its own outline item: {:?}",
        parsed.module.items
    );
    let tree = ItemTree::lower(&parsed);
    let map = DefMap::lower(&tree);
    assert!(map.conflicts().is_empty(), "{:?}", map.conflicts());
    assert!(map.lookup(Space::Value, "before").is_some());
    assert!(
        map.lookup(Space::Value, "after").is_some(),
        "the sibling declaration survives the export assignment"
    );
    assert!(
        map.lookup(Space::Value, "export").is_none(),
        "the assignment declares no binding"
    );
    assert!(tree.find_by_name("export").is_none());
    assert!(
        tree.exports.is_empty(),
        "`export =` joins no named export table: {:?}",
        tree.exports
    );
}

// ------------------------------------------------- cross-file def maps

#[test]
fn import_export_aliases_resolve_in_both_directions() {
    let project = Project::new(&[
        (
            "base.ets",
            "export function helper(): void {}\nexport const value = 1;\n",
        ),
        (
            "mid.ets",
            "export { helper as h, value as v } from './base';\n",
        ),
        (
            "app.ets",
            "import { h, v } from './mid';\nimport { value as vv } from './base';\n",
        ),
    ]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let base = graph.load(&project.path("base.ets")).expect("base loaded");
    let helper = local_id(&base.tree, "helper");
    let value = local_id(&base.tree, "value");

    // Forward: app → mid → base through the alias chain.
    let app = graph.load(&project.path("app.ets")).expect("app loaded");
    let h = app
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "h")
        .expect("h binding");
    let resolved = graph.resolve_binding_def(&app, h).expect("h resolves");
    assert_eq!(resolved.file.path, base.path);
    assert_eq!(resolved.id, Some(helper));
    let vv = app
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "vv")
        .expect("vv binding");
    assert_eq!(
        graph.resolve_binding_def(&app, vv).expect("vv resolves").id,
        Some(value)
    );

    // The loaded module carries its own DefMap over its ItemTree.
    assert_eq!(
        base.def_map.lookup(Space::Value, "helper"),
        Some([helper].as_slice())
    );
    assert_eq!(base.def_map.lookup(Space::Type, "helper"), None);

    // Reverse: the declaring file's reverse dependencies name the importers.
    let reverse = graph.reverse_dependencies(&base.path);
    assert!(
        reverse
            .iter()
            .any(|importer| importer.file.path == app.path && importer.binding.binding == "h")
    );
    assert!(
        reverse
            .iter()
            .any(|importer| importer.binding.binding == "v")
    );

    // The N1 definition feature lands on the same declaration the DefMap
    // resolved: same file, same name range.
    let app_uri = path_to_uri(&project.path("app.ets"));
    let text = app.document.text();
    let offset = text.find("h,").expect("h in source");
    let line = text[..offset].matches('\n').count() as u32;
    let character = (offset - text[..offset].rfind('\n').map_or(0, |at| at + 1)) as u32;
    let lsp_definition = definition(&snapshot, &app_uri, lsp_types::Position { line, character })
        .expect("definition resolves");
    let expected_range = arkts_lsp::features::lsp_projection::to_lsp_range(
        &base.document,
        base.tree
            .get(helper)
            .map(|entry| entry.name_range)
            .expect("helper entry"),
    );
    assert_eq!(lsp_definition.uri, base.uri.parse().expect("uri"));
    assert_eq!(lsp_definition.range, expected_range);
}

#[test]
fn def_map_resolution_agrees_with_the_n1_module_graph_everywhere() {
    let project = Project::new(&[
        (
            "base.ets",
            "export function helper(): void {}\nexport const value = 1;\nexport interface Model { id: number }\n",
        ),
        (
            "mid.ets",
            "export { helper as h, value as v } from './base';\nexport * from './base';\n",
        ),
        (
            "app.ets",
            "import { h, v } from './mid';\nimport { Model as M } from './base';\nimport * as all from './mid';\nconst use = h() + v + 0;\n",
        ),
    ]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    for rel in ["base.ets", "mid.ets", "app.ets"] {
        let file = graph.load(&project.path(rel)).expect("fixture file loaded");
        for binding in &file.tree.imports {
            let via_n1 = graph.resolve_binding(&file, binding);
            let via_def = graph.resolve_binding_def(&file, binding);
            assert_eq!(
                via_n1.is_some(),
                via_def.is_some(),
                "{rel}: {} resolution presence",
                binding.binding
            );
            if let (Some(n1), Some(def)) = (via_n1, via_def) {
                assert_eq!(n1.path, def.file.path, "{rel}: {}", binding.binding);
                assert_eq!(n1.module_target, def.module_target);
                match def.id {
                    Some(id) => {
                        let entry = def.file.tree.get(id).expect("def entry");
                        assert_eq!(entry.name_range, n1.name_range);
                    }
                    None => assert!(def.module_target || n1.name_range.is_empty()),
                }
            }
        }
    }
}

/// A local declaration wins the name a mixed export list spells, while the
/// list's other entries still forward their own bindings: in
/// `import { X, other } …; const X = 1; export { X, other };` the exported `X`
/// is the local declaration (an importer lands in the barrel, not `dep.ets`)
/// and the exported `other` is the import binding (`dep.ets`). The barrel's own
/// import binding `X` keeps its identity — it still resolves to `dep.ets` — so
/// the two same-named identities stay distinct.
#[test]
fn a_local_declaration_wins_the_mixed_export_name_over_a_same_named_import() {
    let project = Project::new(&[
        ("dep.ets", "export const X = 1;\nexport const other = 2;\n"),
        (
            "barrel.ets",
            "import { X, other } from './dep';\nconst X = 10;\nexport { X, other };\n",
        ),
        (
            "app.ets",
            "import { X, other } from './barrel';\nconst total = X + other;\n",
        ),
    ]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let dep = graph.load(&project.path("dep.ets")).expect("dep loaded");
    let barrel = graph
        .load(&project.path("barrel.ets"))
        .expect("barrel loaded");
    let app = graph.load(&project.path("app.ets")).expect("app loaded");
    let app_binding = |name: &str| {
        app.tree
            .imports
            .iter()
            .find(|binding| binding.binding == name)
            .unwrap_or_else(|| panic!("app has no `{name}` binding"))
    };

    // One list, two targets: the local declaration and the forwarded binding.
    let x = graph
        .resolve_binding_def(&app, app_binding("X"))
        .expect("`X` resolves");
    assert_eq!(
        x.file.path, barrel.path,
        "the local declaration wins the exported name"
    );
    assert_eq!(x.id, Some(local_id(&barrel.tree, "X")));
    let other = graph
        .resolve_binding_def(&app, app_binding("other"))
        .expect("`other` resolves");
    assert_eq!(other.file.path, dep.path);
    assert_eq!(other.id, Some(local_id(&dep.tree, "other")));

    // The barrel's import clause keeps its own identity, one name apart from
    // the export row: the *binding* `X` is still `dep.ets`'s declaration, and
    // the export row is not a forward.
    let barrel_x = barrel
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "X")
        .expect("the barrel imports `X`");
    let resolved = graph
        .resolve_binding_def(&barrel, barrel_x)
        .expect("the import binding resolves");
    assert_eq!(resolved.file.path, dep.path);
    assert_eq!(resolved.id, Some(local_id(&dep.tree, "X")));
    let entry = barrel
        .tree
        .exports
        .iter()
        .find(|entry| entry.exported == "X")
        .expect("the export row");
    assert!(
        graph.forward_target(&barrel, entry).is_none(),
        "the export row sources the local declaration, it forwards nothing"
    );
}

#[test]
fn circular_imports_resolve_through_the_cycle_guard() {
    let project = Project::new(&[
        ("a.ets", "import { b } from './b';\nexport const a = 1;\n"),
        ("b.ets", "import { a } from './a';\nexport const b = 2;\n"),
    ]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let a = graph.load(&project.path("a.ets")).expect("a loaded");
    let b = graph.load(&project.path("b.ets")).expect("b loaded");
    let binding_b = a.tree.imports.first().expect("a imports b");
    let resolved_b = graph
        .resolve_binding_def(&a, binding_b)
        .expect("b resolves");
    assert_eq!(resolved_b.file.path, b.path);
    assert_eq!(resolved_b.id, Some(local_id(&b.tree, "b")));

    let binding_a = b.tree.imports.first().expect("b imports a");
    let resolved_a = graph
        .resolve_binding_def(&b, binding_a)
        .expect("a resolves");
    assert_eq!(resolved_a.file.path, a.path);
    assert_eq!(resolved_a.id, Some(local_id(&a.tree, "a")));
}

// ------------------------------------ cross-file query surface (N1 follow-up)

#[test]
fn reverse_dependencies_lists_importers_by_binding() {
    let project = Project::new(&[
        (
            "base.ets",
            "export const value = 1;\nexport function helper(): void {}\n",
        ),
        ("other.ets", "export const unrelated = 1;\n"),
        (
            "first.ets",
            "import { value, helper } from './base';\nconst total = value + helper();\n",
        ),
        (
            "second.ets",
            "import * as base from './base';\nimport { unrelated } from './other';\nconst all = base.value + unrelated;\n",
        ),
    ]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let base = graph.load(&project.path("base.ets")).expect("base loaded");
    let reverse = graph.reverse_dependencies(&base.path);

    // One entry per binding (the namespace binding of `second.ets` and both
    // named bindings of `first.ets`), already sorted by importer URI.
    let first = path_to_uri(&project.path("first.ets"));
    let second = path_to_uri(&project.path("second.ets"));
    let summary: Vec<(String, String, bool)> = reverse
        .iter()
        .map(|importer| {
            (
                importer.file.uri.clone(),
                importer.binding.binding.clone(),
                importer
                    .resolved
                    .as_ref()
                    .is_some_and(|resolved| resolved.path == base.path),
            )
        })
        .collect();
    let mut expected = vec![
        (first.clone(), "value".to_string(), true),
        (first, "helper".to_string(), true),
        (second, "base".to_string(), true),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(summary, expected);

    // The target itself is never an importer of itself, and a query repeats
    // bit-for-bit (the graph's memoization never changes the answer).
    assert!(
        reverse
            .iter()
            .all(|importer| importer.file.path != base.path)
    );
    let again: Vec<(String, String)> = graph
        .reverse_dependencies(&base.path)
        .iter()
        .map(|importer| (importer.file.uri.clone(), importer.binding.binding.clone()))
        .collect();
    let once: Vec<(String, String)> = reverse
        .iter()
        .map(|importer| (importer.file.uri.clone(), importer.binding.binding.clone()))
        .collect();
    assert_eq!(again, once);
}

#[test]
fn exported_name_reports_export_names_for_top_level_declarations() {
    let project = Project::new(&[(
        "main.ets",
        "export const value = 1;\nfunction helper(): void {}\nexport { helper as h };\n\
         export default function greet(): void {}\nconst hidden = 1;\n",
    )]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let file = graph.load(&project.path("main.ets")).expect("main loaded");

    let name_range = |name: &str| {
        file.tree
            .find_by_name(name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .name_range
    };
    assert_eq!(
        file.exported_name(name_range("value")).as_deref(),
        Some("value")
    );
    assert_eq!(
        file.exported_name(name_range("helper")).as_deref(),
        Some("h"),
        "the export clause alias is the exported name"
    );
    assert_eq!(
        file.exported_name(name_range("greet")).as_deref(),
        Some("default")
    );
    assert_eq!(
        file.exported_name(name_range("hidden")),
        None,
        "an unexported declaration has no exported name"
    );
    assert_eq!(
        file.exported_name(arkts_lsp::text::TextRange::empty(0u32.into())),
        None,
        "an unknown span is not a top-level declaration"
    );
}

// ------------------------------------------------------- summary (N4)

#[test]
fn body_edits_leave_the_summary_stable_and_signature_edits_do_not() {
    let before = item_tree("function f() { return 1; }\nconst g = f();\n").summary();
    let body_edit =
        item_tree("function f() { return 1 + 2 + 3; /* expanded */ }\nconst g = f();\n").summary();
    assert_eq!(before, body_edit, "body text is not ItemTree content");

    let signature_edit =
        item_tree("function f(x: number) { return 1; }\nconst g = f();\n").summary();
    assert_ne!(before, signature_edit, "signature changes are content");

    // Module binding structure participates in the summary too.
    let import_edit =
        item_tree("function f() { return 1; }\nconst g = f();\nimport { h } from './x';\n");
    assert_ne!(before, import_edit.summary());
}

// ------------------------------------------------------- binder bridge

#[test]
fn function_body_scopes_carry_their_item_tree_owner() {
    let project = Project::new(&[(
        "main.ets",
        "function outer() { const inner = 1; }\nconst top = 2;\n",
    )]);
    let snapshot = project.host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let file = graph.load(&project.path("main.ets")).expect("main loaded");

    let scope = &file.scope;
    let body = scope
        .child_scopes
        .iter()
        .find(|scope| scope.kind == ScopeKind::FunctionBody)
        .expect("function body scope");
    assert_eq!(body.owner, Some(local_id(&file.tree, "outer")));
    assert_eq!(scope.owner, None, "the module scope has no owner");
}
