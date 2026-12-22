//! `import lazy`: parser marker -> typed clause -> ItemTree -> module load ->
//! resolution, references, rename and navigation.
//!
//! The fixture is one ArkTS page that uses every accepted lazy clause shape
//! (named, aliased named and default) against one `.ets` dependency.
//! The assertions use observable HAPX answers: the lossless CST, the legacy
//! outline, the typed `ImportDeclaration` view, the `ItemTree` import table,
//! the bound module scope, the load closure and definition/reference/rename
//! results.
//!
//! The negative half lives beside the positive one: a default binding named
//! `lazy` is not the modifier, a TS/JS parse cannot acquire the ArkTS marker,
//! malformed lazy clauses still report and leave the next declaration alone,
//! namespace and lazy + `type` combinations are rejected without binding a
//! name, and the modifier token is never an import binding or a rename
//! occurrence.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::item_tree::{ImportBinding, ImportedName, ItemTree, SymbolSpaces};
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::scope::{bind_parsed, find_symbol, lookup_symbol};
use arkts_lsp::analysis::symbol::{Namespace, SymbolKind};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::syntax::config::ParseConfig;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{Document, LanguageKind, TextPosition, path_to_uri};
use arkts_lsp_test_support::answers::{apply_edits, rename_edits, touched_uris};
use arkts_lsp_test_support::coords::{offset_of, position_at};
use arkts_lsp_test_support::protocol::path_uri;
use arkts_lsp_test_support::snapshot::{host_with, preloaded_host};

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/lazy-import/project";
const ETS: &str = "/lazy-import/project/entry/src/main/ets";
const PAGE: &str = "/lazy-import/project/entry/src/main/ets/page.ets";
const DEP: &str = "/lazy-import/project/entry/src/main/ets/dep.ets";

/// One clause of each accepted lazy form, then a value use of each local
/// binding. The dependency below is the single resolved export target.
const PAGE_TEXT: &str = "\
import lazy { named } from './dep';
import lazy { aliasable as renamed } from './dep';
import lazy make from './dep';
export const n = named();
export const a = renamed;
export const m = make();
";

const DEP_TEXT: &str = "\
export function named(): number { return 1; }
export const aliasable = 2;
export default function make(): number { return 2; }
";

fn project() -> Arc<ProjectModel> {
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
        config_digest: "lazy-import".to_string(),
    })
}

fn position_in(text: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(text, offset_of(text, needle, occurrence))
}

fn location(uri: &str, text: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    let start = offset_of(text, needle, occurrence);
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: lsp_types::Range {
            start: position_at(text, start),
            end: position_at(text, start + needle.len()),
        },
    }
}

fn render_location(location: &lsp_types::Location) -> String {
    format!(
        "{}:{}:{}",
        location.uri.as_str(),
        location.range.start.line,
        location.range.start.character
    )
}

fn binding_summary(binding: &ImportBinding) -> String {
    match &binding.imported {
        ImportedName::Default => format!("{}:Default", binding.binding),
        ImportedName::Namespace => format!("{}:Namespace", binding.binding),
        ImportedName::Named { name, .. } => format!("{}:Named({name})", binding.binding),
    }
}

fn text_of(text: &str, range: arkts_lsp::text::TextRange) -> &str {
    &text[usize::from(range.start())..usize::from(range.end())]
}

// ------------------------------------------------------- parser -> binding

#[test]
fn every_lazy_form_lowers_to_the_same_binding_as_its_ordinary_clause() {
    let config = ParseConfig::arkts();
    let parsed = parse_with_config(PAGE_TEXT, config);
    assert!(
        parsed.errors.is_empty(),
        "all three accepted lazy shapes parse cleanly: {:?}",
        parsed.errors
    );
    assert_eq!(parsed.green.text(), PAGE_TEXT, "the lazy CST is lossless");

    // The legacy outline: the modifier is not the name, and every clause still
    // hands the loader its specifier.
    let imports: Vec<_> = parsed
        .module
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Import)
        .collect();
    assert_eq!(imports.len(), 3);
    for (index, item) in imports.iter().enumerate() {
        assert_eq!(
            item.module_specifier.as_deref(),
            Some("./dep"),
            "clause {index} still names its dependency"
        );
        assert!(
            !item.import_names.iter().any(|name| name == "lazy"),
            "clause {index}: the modifier is never an outline import name"
        );
    }
    assert_eq!(
        imports
            .iter()
            .map(|item| item.name.as_deref())
            .collect::<Vec<_>>(),
        [Some("named"), Some("aliasable"), Some("make")]
    );

    let tree = ItemTree::lower(&parsed);
    assert_eq!(
        tree.imports.iter().map(binding_summary).collect::<Vec<_>>(),
        [
            "named:Named(named)",
            "renamed:Named(aliasable)",
            "make:Default"
        ],
        "the lazy modifier does not change the imported names"
    );
    assert_eq!(tree.import_clauses.len(), 3);
    assert!(
        tree.import_clauses.iter().all(|clause| clause.lazy),
        "the typed ItemTree clause carries the lazy flag"
    );
    assert!(
        tree.import_clauses
            .iter()
            .all(|clause| !clause.type_only && clause.specifier == "./dep"),
        "lazy is not type-only and keeps the specifier"
    );
    for (clause, bindings) in
        tree.import_clauses
            .iter()
            .zip([&["named"][..], &["renamed"][..], &["make"][..]])
    {
        assert_eq!(
            clause
                .bindings
                .iter()
                .map(|binding| binding.binding.as_str())
                .collect::<Vec<_>>(),
            bindings
        );
        assert_eq!(
            clause.bindings[0].space,
            SymbolSpaces::VALUE | SymbolSpaces::TYPE
        );
    }
    for binding in &tree.imports {
        assert_eq!(
            text_of(PAGE_TEXT, binding.binding_range),
            binding.binding,
            "the binding's own token is its local alias"
        );
        assert!(
            text_of(PAGE_TEXT, binding.binding_range) != "lazy",
            "the modifier token is never a binding range"
        );
    }
    assert!(
        tree.items
            .iter()
            .all(|item| item.name.as_deref() != Some("lazy")),
        "no value-space declaration is introduced for the modifier"
    );

    // The scope binder reads the same clause table: three import symbols with
    // the aliases' own name tokens and no symbol named `lazy`.
    let scope = bind_parsed(&parsed);
    assert!(find_symbol(&scope, "lazy").is_none());
    for (name, binding) in tree
        .imports
        .iter()
        .map(|binding| (binding.binding.as_str(), binding))
    {
        let symbol = find_symbol(&scope, name).unwrap_or_else(|| panic!("missing import {name}"));
        assert_eq!(symbol.kind, SymbolKind::Import);
        assert_eq!(symbol.name_range, binding.binding_range);
    }
    let use_offset = offset_of(PAGE_TEXT, "named", 1);
    assert_eq!(
        lookup_symbol(
            &scope,
            TextPosition::from(use_offset as u32),
            "named",
            Namespace::Value
        )
        .map(|symbol| symbol.kind),
        Some(SymbolKind::Import),
        "a use site of the lazy binding resolves to its import symbol"
    );
}

#[test]
fn lazy_default_and_named_clause_lowers_and_binds_like_an_ordinary_clause() {
    let source = "import lazy make, { named as renamed } from './dep';\nexport const a = make();\nexport const b = renamed;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(
        parsed.errors.is_empty(),
        "a lazy default plus named clause parses cleanly: {:?}",
        parsed.errors
    );
    let tree = ItemTree::lower(&parsed);
    assert_eq!(
        tree.imports.iter().map(binding_summary).collect::<Vec<_>>(),
        ["make:Default", "renamed:Named(named)"]
    );
    assert_eq!(tree.import_clauses.len(), 1);
    assert!(tree.import_clauses[0].lazy);
    assert!(!tree.import_clauses[0].type_only);
    assert_eq!(tree.import_clauses[0].specifier, "./dep");

    let scope = bind_parsed(&parsed);
    for name in ["make", "renamed"] {
        assert_eq!(
            find_symbol(&scope, name)
                .unwrap_or_else(|| panic!("missing lazy import binding {name}"))
                .kind,
            SymbolKind::Import
        );
    }
    assert!(find_symbol(&scope, "lazy").is_none());
}

// --------------------------------------------------------- load and resolve

#[test]
fn lazy_imports_are_load_edges_and_resolve_to_their_dependency() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(DEP, DEP_TEXT);
    let mut host = host_with(project(), io.clone());

    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert_eq!(
        report.files, 2,
        "all three lazy clauses put the dependency in the load closure"
    );
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(
        io.text_reads(),
        vec![PathBuf::from(PAGE), PathBuf::from(DEP)],
        "the loader read the page and the one shared target once"
    );

    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.text_for_path(Path::new(DEP)).as_deref(),
        Some(DEP_TEXT),
        "the target is a published input"
    );
    let graph = ModuleGraph::new(&snapshot);
    let page = graph.load(Path::new(PAGE)).expect("the page is published");
    assert_eq!(page.tree.imports.len(), 3);
    for binding in &page.tree.imports {
        let resolved = graph
            .resolve_binding_def(&page, binding)
            .unwrap_or_else(|| panic!("{} does not resolve", binding.binding));
        assert_eq!(resolved.file.path, PathBuf::from(DEP));
        assert!(!resolved.module_target);
        let id = resolved
            .id
            .expect("a named declaration, not a module target");
        let name = match &binding.imported {
            ImportedName::Default => "make",
            ImportedName::Named { name, .. } => name.as_str(),
            ImportedName::Namespace => unreachable!(),
        };
        let entry = resolved.file.tree.get(id).expect("entry in target tree");
        assert_eq!(entry.name.as_deref(), Some(name));
    }
}

// ------------------------------------------------- navigation and queries

#[test]
fn lazy_import_navigation_reaches_the_resolved_export_and_references_ignore_the_modifier() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(DEP, DEP_TEXT);
    let mut host = host_with(project(), io);
    host.open(Document::from_path(
        path_uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let page_uri = path_uri(PAGE);
    let dep_uri = path_uri(DEP);

    for (needle, occurrence, target, target_occurrence) in [
        ("named", 1, "named", 0),
        ("renamed", 1, "aliasable", 0),
        ("make", 1, "make", 0),
    ] {
        assert_eq!(
            definition(
                &snapshot,
                &page_uri,
                position_in(PAGE_TEXT, needle, occurrence)
            ),
            Some(location(&dep_uri, DEP_TEXT, target, target_occurrence)),
            "definition of {needle}#{occurrence} lands on the dependency's exported declaration"
        );
    }

    // References from the dependency's declaration include the lazy import's
    // local binding and every use, and never the modifier token.
    let refs = references(&snapshot, &dep_uri, position_in(DEP_TEXT, "named", 0), true);
    let rendered: Vec<String> = refs.iter().map(render_location).collect();
    let expected = vec![
        render_location(&location(&dep_uri, DEP_TEXT, "named", 0)),
        render_location(&location(&page_uri, PAGE_TEXT, "named", 0)),
        render_location(&location(&page_uri, PAGE_TEXT, "named", 1)),
    ];
    assert_eq!(
        rendered, expected,
        "declaration, lazy import binding and direct use"
    );
    assert!(
        refs.iter().all(|location| {
            location.uri.as_str() == page_uri || location.uri.as_str() == dep_uri
        }),
        "references stay in the page and its dependency"
    );
    assert!(
        !refs.iter().any(|location| {
            location.uri.as_str() == page_uri
                && location.range.start == position_in(PAGE_TEXT, "lazy", 0)
        }),
        "the lazy modifier is not a reference"
    );
    assert!(
        references(
            &snapshot,
            &page_uri,
            position_in(PAGE_TEXT, "lazy", 0),
            true
        )
        .is_empty(),
        "the modifier itself resolves to no symbol"
    );
}

// --------------------------------------------------------------- rename

const RENAME_PAGE: &str = "\
import lazy { named } from './dep';

export const n = named();
";

const RENAME_DEP: &str = "\
export function named(): number {
  return 1;
}
";

#[test]
fn renaming_a_lazy_imports_export_updates_the_modifier_clause_and_its_use() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, RENAME_PAGE).add_file(DEP, RENAME_DEP);
    let host = preloaded_host(project(), io);
    assert!(
        host.project_inputs_complete(),
        "the fixture preload publishes the complete project table: {:?}",
        host.input_completeness()
    );
    let snapshot = host.snapshot();
    let page_uri = path_uri(PAGE);
    let dep_uri = path_uri(DEP);
    let use_position = position_in(RENAME_PAGE, "named", 1);

    let prepared = prepare_rename(&snapshot, &page_uri, use_position)
        .expect("the lazy-loaded export's use is renameable");
    let prepare_range = match prepared {
        lsp_types::PrepareRenameResponse::Range(range) => range,
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            assert_eq!(placeholder, "named");
            range
        }
        other => panic!("expected a range, got {other:?}"),
    };
    assert_eq!(
        prepare_range,
        location(&page_uri, RENAME_PAGE, "named", 1).range
    );

    let edit = rename(&snapshot, &page_uri, use_position, "renamedFn")
        .expect("rename request succeeds")
        .expect("the resolved export has a rename edit");
    assert_eq!(
        touched_uris(&edit),
        {
            let mut uris = vec![page_uri.clone(), dep_uri.clone()];
            uris.sort();
            uris
        },
        "the rename reaches the dependency and the lazy importer"
    );
    let new_page = apply_edits(RENAME_PAGE, &rename_edits(&edit, &page_uri));
    let new_dep = apply_edits(RENAME_DEP, &rename_edits(&edit, &dep_uri));
    assert_eq!(
        new_page, "import lazy { renamedFn } from './dep';\n\nexport const n = renamedFn();\n",
        "the lazy modifier stays in place and both local occurrences are renamed"
    );
    assert_eq!(
        new_dep, "export function renamedFn(): number {\n  return 1;\n}\n",
        "the resolved declaration is renamed"
    );

    // Apply the edit product to a fresh host and re-resolve: the renamed lazy
    // import still points at the renamed dependency export.
    let after_io = Arc::new(MemLoaderIo::new());
    after_io
        .add_file(PAGE, new_page.clone())
        .add_file(DEP, new_dep.clone());
    let after = preloaded_host(project(), after_io);
    let after_snapshot = after.snapshot();
    assert_eq!(
        definition(
            &after_snapshot,
            &page_uri,
            position_in(&new_page, "renamedFn", 1)
        ),
        Some(location(&dep_uri, &new_dep, "renamedFn", 0)),
        "the applied rename re-resolves through the lazy clause"
    );
    assert!(after.project_inputs_complete());
}

// --------------------------------------------------------- negative fixtures

#[test]
fn a_default_binding_named_lazy_is_not_a_modifier_in_the_full_lowerer() {
    let source = "import lazy, { x } from './dep';\nexport const use = x;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
    let tree = ItemTree::lower(&parsed);
    assert_eq!(
        tree.imports.iter().map(binding_summary).collect::<Vec<_>>(),
        ["lazy:Default", "x:Named(x)"]
    );
    assert_eq!(tree.import_clauses.len(), 1);
    assert!(
        !tree.import_clauses[0].lazy,
        "a comma keeps `lazy` in the default binding slot"
    );
    let scope = bind_parsed(&parsed);
    assert_eq!(
        find_symbol(&scope, "lazy").map(|symbol| symbol.kind),
        Some(SymbolKind::Import),
        "`lazy` is an ordinary import binding here"
    );
}

#[test]
fn a_malformed_lazy_clause_reports_and_the_next_declaration_survives() {
    let source = "import lazy { Foo }\nexport const use = 1;\n";
    let parsed = parse_with_config(source, ParseConfig::arkts());
    assert_eq!(parsed.green.text(), source);
    assert!(
        parsed
            .errors
            .iter()
            .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport)),
        "the missing `from './dep'` is reported: {:?}",
        parsed.errors
    );
    assert!(
        parsed
            .module
            .items
            .iter()
            .any(|item| item.kind == ItemKind::Const && item.name.as_deref() == Some("use")),
        "the export after the malformed clause is its own item: {:?}",
        parsed
            .module
            .items
            .iter()
            .map(|item| (item.kind, item.name.as_deref()))
            .collect::<Vec<_>>()
    );
    let tree = ItemTree::lower(&parsed);
    assert_eq!(
        tree.imports.iter().map(binding_summary).collect::<Vec<_>>(),
        ["Foo:Named(Foo)"]
    );
    assert_eq!(
        tree.import_clauses[0].specifier_range, None,
        "a clause with no specifier contributes no load edge"
    );
}

#[test]
fn rejected_lazy_namespace_and_type_forms_bind_nothing_and_recover() {
    for (name, source) in [
        (
            "namespace",
            "import lazy * as ns from './dep';\nexport const use = 1;\n",
        ),
        (
            "default binding and namespace",
            "import lazy Foo, * as ns from './dep';\nexport const use = 1;\n",
        ),
        (
            "default binding named type and namespace",
            "import lazy type, * as ns from './dep';\nexport const use = 1;\n",
        ),
        (
            "type modifier with named list",
            "import lazy type { X } from './dep';\nexport const use = 1;\n",
        ),
        (
            "type modifier with namespace",
            "import lazy type * as ns from './dep';\nexport const use = 1;\n",
        ),
        (
            "type modifier with default binding",
            "import lazy type X from './dep';\nexport const use = 1;\n",
        ),
    ] {
        let parsed = parse_with_config(source, ParseConfig::arkts());
        assert_eq!(parsed.green.text(), source, "{name}: lossless CST");
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport)),
            "{name}: rejected with a malformed-import diagnostic: {:?}",
            parsed.errors
        );
        let tree = ItemTree::lower(&parsed);
        assert!(
            tree.imports.is_empty(),
            "{name}: no import binding from the rejected shape: {:?}",
            tree.imports.iter().map(binding_summary).collect::<Vec<_>>()
        );
        assert_eq!(tree.import_clauses.len(), 1);
        assert!(tree.import_clauses[0].lazy);
        assert!(tree.import_clauses[0].bindings.is_empty());

        let scope = bind_parsed(&parsed);
        assert!(
            scope
                .symbols
                .iter()
                .all(|symbol| symbol.kind != SymbolKind::Import),
            "{name}: the scope binds no import name"
        );
        assert!(
            find_symbol(&scope, "use").is_some(),
            "{name}: the following declaration survives as its own symbol"
        );
        let import = parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .expect("one import item");
        assert_eq!(import.name, None, "{name}: no outline import name");
        assert!(
            import.import_names.is_empty(),
            "{name}: no outline import names"
        );
    }
}
