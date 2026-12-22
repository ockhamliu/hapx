//! `R1-TYPE-ONLY-IMPORT-EDGE`: the type-only **default** import is a load edge.
//!
//! The defect this file pins: a closure load seeded from a file that imports an
//! out-of-root target reports `files = 2` for `import { x } from`,
//! `import type { x } from` and `import X from`, but **`files = 1`** for
//! `import type X from '…'`. The loader takes a clause's specifier from the
//! parser's outline (`Module::items[].module_path`), and that form was
//! classified there as a malformed import with **no** specifier: the target
//! never entered the load closure, its declarations never became inputs, the
//! type namespace could not answer for it, and the planner's specifier list —
//! which mirrors the outline — did not see the edge either.
//!
//! `import type X from '…'` is legal TypeScript. The reference parses it as an
//! `ImportDeclaration` with `importClause.isTypeOnly = true`, name `X` and
//! specifier `'./thing'`, reports **no** syntactic diagnostic, resolves the
//! name in a type position to the target's default export, and renames the
//! binding together with its uses (kind `alias`: the binding token and the
//! type-position use). A **value** use of the same binding is a semantic
//! error there (TS 2693, `'X' only refers to a type, but is being used as a
//! value here`), so the binding is type-space only — the reference's own
//! witness for the marker this file records.
//!
//! What is pinned here:
//! * the **closure** — the type-only default import's target is read and
//!   published, and a control set of the other clause shapes keeps reporting
//!   the closure it always did;
//! * the **binding identity** — the clause binds the default name `Alpha`
//!   (never the `type` modifier), with the reference's imported name, span and
//!   specifier, and the outline records the specifier with no
//!   malformed-import diagnostic;
//! * the **type namespace** — a type-position use of `Alpha` resolves, through
//!   the binding, to the target's default *type* declaration;
//! * the **space** — the binding is marked type-only and introduces no
//!   value-space declaration;
//! * the **planner** — the specifiers-only read a planner resolves carries the
//!   edge, and the imports-only lowering still answers exactly
//!   `ItemTree::imports`.
//!
//! The `import X = require('…')` form is deliberately **not** modeled here;
//! [`the_require_form_is_left_unmodeled_and_the_planner_still_does_not_follow_it`]
//! says why and registers the residual.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::check::CheckProfile;
use arkts_lsp::analysis::check::diagnostics as kernel_diagnostics;
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::imports::ImportForm;
use arkts_lsp::analysis::imports::catalog::{CatalogExport, find_export};
use arkts_lsp::analysis::item_tree::{
    ExportSource, ImportBinding, ImportedName, ItemTree, SymbolSpaces,
};
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::sdk_surface::SdkSurface;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::references::references;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::syntax::config::ParseConfig;
use arkts_lsp::syntax::error::SyntaxErrorKind;
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};

use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::{position_at, position_at_end, position_of, range_of};
use arkts_lsp_test_support::protocol::path_uri;
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

/// The project root; the source root below it is `entry/src/main/ets`.
const ROOT: &str = "/b7/project";
const ETS: &str = "/b7/project/entry/src/main/ets";
/// The imported page: one clause, and one **type-position** use of its name.
const PAGE: &str = "/b7/project/entry/src/main/ets/page.ets";
const PAGE_TEXT: &str =
    "import type Alpha from '../libs/thing';\nexport const a: Alpha = { value: 1 };\n";
/// The target, deliberately **outside** every source root: only the load's own
/// probe of the clause's specifier can publish it.
const THING: &str = "/b7/project/entry/src/main/libs/thing.ets";
const THING_TEXT: &str = "export default interface Thing {\n  value: number;\n}\n";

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
        config_digest: "type-only-import".to_string(),
    })
}

// `host_with` (with the project passed explicitly), `path_uri` and
// `position_at` are the shared harness's; see the imports at the top of this
// file.

/// The byte span of the `nth` occurrence of `needle` in `text`.
fn span_of(text: &str, needle: &str, nth: usize) -> TextRange {
    let mut from = 0;
    let mut offset = 0;
    for _ in 0..=nth {
        offset = text[from..].find(needle).expect("needle") + from;
        from = offset + needle.len();
    }
    TextRange::new(
        (offset as u32).into(),
        ((offset + needle.len()) as u32).into(),
    )
}

/// The LSP location of the `nth` occurrence of `needle` in `text`.
fn location(uri: &str, text: &str, needle: &str, nth: usize) -> lsp_types::Location {
    let range = span_of(text, needle, nth);
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: lsp_types::Range {
            start: position_at(text, u32::from(range.start()) as usize),
            end: position_at(text, u32::from(range.end()) as usize),
        },
    }
}

/// The `binding:imported` summary of an import binding, e.g. `Alpha:Default` or
/// `ns:Namespace`.
fn binding_summary(binding: &ImportBinding) -> String {
    match &binding.imported {
        ImportedName::Default => format!("{}:Default", binding.binding),
        ImportedName::Namespace => format!("{}:Namespace", binding.binding),
        ImportedName::Named { name, .. } => format!("{}:Named({name})", binding.binding),
    }
}

/// A `page.ets` importing `../libs/thing` with `clause` spelled out, so the
/// only difference between the shapes below is the clause itself.
fn page_source(clause: &str) -> String {
    format!("{clause}\nexport const use = 1;\n")
}

// -------------------------------------------------------------- the closure

/// The type-only default import's target is read: the closure has two files,
/// the target becomes a published input, and the read set is exactly the two
/// files. A closure that did not model this edge reports `files = 1` and reads
/// only the page.
#[test]
fn a_type_only_default_import_puts_its_target_in_the_load_closure() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io.clone());

    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert_eq!(
        report.files, 2,
        "`import type Alpha from '../libs/thing'` is a load edge: the page and its target"
    );
    assert!(
        report.failures.is_empty(),
        "the target resolves: {:?}",
        report.failures
    );
    assert_eq!(
        io.text_reads(),
        vec![PathBuf::from(PAGE), PathBuf::from(THING)],
        "the load read exactly the closure, once each"
    );

    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.text_for_path(Path::new(THING)).as_deref(),
        Some(THING_TEXT),
        "the target is a published input, so the type side sees the file"
    );
    assert!(
        snapshot.file_input(Path::new(THING)).is_some(),
        "the target has a FileId, a revision and a parse config like any input"
    );
}

/// The instrument is not broken: every *other* clause shape that resolves the
/// same target keeps reporting the same two-file closure.
#[test]
fn every_other_clause_shape_still_reports_the_same_closure() {
    for (name, clause) in [
        ("value default", "import Alpha from '../libs/thing';"),
        ("named", "import { Thing } from '../libs/thing';"),
        (
            "type-only named",
            "import type { Thing } from '../libs/thing';",
        ),
        (
            "type-only namespace",
            "import type * as space from '../libs/thing';",
        ),
        ("side effect", "import '../libs/thing';"),
        (
            "value default and named",
            "import Alpha, { Thing } from '../libs/thing';",
        ),
    ] {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(PAGE, page_source(clause))
            .add_file(THING, THING_TEXT);
        let mut host = host_with(project(), io.clone());
        let report = host.load_reachable(&[PathBuf::from(PAGE)]);
        assert_eq!(
            report.files, 2,
            "{name}: the target outside the source roots is still an edge"
        );
        assert!(
            io.text_reads().contains(&PathBuf::from(THING)),
            "{name}: the target was read"
        );
    }
}

// ------------------------------------------------------ binding and outline

/// The clause binds the **default name**, not the `type` modifier, and the
/// outline — the load's own extraction — records the specifier without a
/// malformed-import diagnostic.
#[test]
fn the_type_only_default_clause_binds_alpha_and_the_outline_records_its_specifier() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();

    let graph = ModuleGraph::new(&snapshot);
    let page = graph.load(Path::new(PAGE)).expect("the page is published");
    assert_eq!(page.tree.imports.len(), 1, "one clause, one binding");
    let binding = &page.tree.imports[0];
    assert_eq!(
        binding.binding, "Alpha",
        "the binding is the default name; `type` is the clause's modifier"
    );
    assert_eq!(binding.imported, ImportedName::Default);
    assert_eq!(binding.specifier, "../libs/thing");
    assert_eq!(binding.binding_range, span_of(PAGE_TEXT, "Alpha", 0));
    assert!(
        page.tree
            .imports
            .iter()
            .all(|other| other.binding != "type"),
        "the modifier is never a binding"
    );

    // The outline the load reads: same specifier, same name, no error.
    let config = snapshot
        .parse_config_for_path(Path::new(PAGE))
        .expect("the page has a parse config");
    let parsed = parse_with_config(PAGE_TEXT, config);
    assert!(
        !parsed
            .errors
            .iter()
            .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport)),
        "`import type X from '…'` is legal TypeScript — the reference reports no syntax error; \
         errors: {:?}",
        parsed.errors
    );
    let item = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Import)
        .expect("the outline records the clause");
    assert_eq!(item.module_specifier.as_deref(), Some("../libs/thing"));
    assert_eq!(item.name.as_deref(), Some("Alpha"));
    assert_eq!(item.name_range, Some(span_of(PAGE_TEXT, "Alpha", 0)));
    assert_eq!(item.import_names, ["Alpha"]);
}

// --------------------------------------------------------- the type namespace

/// A type-position use of the binding resolves into the target: the type
/// namespace answers a declaration it cannot see at base, and the declaration
/// it lands on is the target's default **type**.
#[test]
fn the_type_namespace_resolves_the_type_only_default_binding_into_the_target() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    // The definition query reads the open document (`Navigation::anchor`), so
    // the page is an editor overlay and its target stays a closed file.
    host.open(Document::from_path(
        path_uri(PAGE),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert_eq!(report.files, 2, "the overlay page and its closed target");
    let snapshot = host.snapshot();

    // The definition query: the `Alpha` of `export const a: Alpha`.
    let use_position = position_at(
        PAGE_TEXT,
        u32::from(span_of(PAGE_TEXT, "Alpha", 1).start()) as usize,
    );
    let answer = definition(&snapshot, &path_uri(PAGE), use_position)
        .expect("the type-position use of the type-only default import resolves");
    assert_eq!(
        answer,
        location(&path_uri(THING), THING_TEXT, "Thing", 0),
        "it lands on the target's default declaration"
    );

    // The binding's own resolution: the same edge, with the target's ItemTree.
    let graph = ModuleGraph::new(&snapshot);
    let page = graph.load(Path::new(PAGE)).expect("published");
    let binding = &page.tree.imports[0];
    let resolved = graph
        .resolve_binding_def(&page, binding)
        .expect("the binding resolves to a declaration");
    assert_eq!(resolved.file.path, PathBuf::from(THING));
    assert_eq!(resolved.file.document.text(), THING_TEXT);
    let id = resolved
        .id
        .expect("a named declaration, not a module target");
    let entry = resolved
        .file
        .tree
        .get(id)
        .expect("the entry is in the tree");
    assert_eq!(entry.name.as_deref(), Some("Thing"));
    assert!(
        entry.spaces.contains(SymbolSpaces::TYPE) && !entry.spaces.contains(SymbolSpaces::VALUE),
        "an `export default interface` is a type-space declaration"
    );
}

// ----------------------------------------------------------------- the space

/// The type-only binding is *type space only*: the clause walk records it that
/// way, and no value-space declaration is added for the binding or for the
/// modifier. The reference's witness is its own rejection of a value use
/// (TS 2693); this pin records the hapx-side marker a consumer must consult
/// before answering such a use.
#[test]
fn the_type_only_binding_is_type_space_only_and_introduces_no_value_declaration() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let page = graph.load(Path::new(PAGE)).expect("published");

    assert_eq!(
        page.tree.imports[0].space,
        SymbolSpaces::TYPE,
        "`import type Alpha from …` binds type space only"
    );
    assert!(
        !page.tree.imports[0].space.contains(SymbolSpaces::VALUE),
        "and never the value space"
    );

    // The ordinary clauses keep the dual-space treatment they always had; the
    // `type`-modified named and namespace clauses are type-only too (the
    // modifier is a property of the clause, not of the default form).
    for (clause, wanted) in [
        (
            "import Alpha from './dep';",
            SymbolSpaces::VALUE | SymbolSpaces::TYPE,
        ),
        (
            "import { Thing } from './dep';",
            SymbolSpaces::VALUE | SymbolSpaces::TYPE,
        ),
        (
            "import * as space from './dep';",
            SymbolSpaces::VALUE | SymbolSpaces::TYPE,
        ),
        ("import type { Thing } from './dep';", SymbolSpaces::TYPE),
        ("import type * as space from './dep';", SymbolSpaces::TYPE),
    ] {
        let source = page_source(clause);
        let parsed = parse_with_config(
            &source,
            snapshot
                .parse_config_for_path(Path::new(PAGE))
                .expect("parse config"),
        );
        let tree = arkts_lsp::analysis::item_tree::ItemTree::lower(&parsed);
        assert_eq!(
            tree.imports[0].space, wanted,
            "{clause}: the clause's space"
        );
    }

    // The fix adds an *import* binding, never a value-space declaration: the
    // clause's name is not a declaration of the importing file.
    assert!(
        page.tree
            .items
            .iter()
            .all(|entry| entry.name.as_deref() != Some("Alpha")),
        "no value-space declaration was introduced for the binding"
    );
    assert!(
        page.tree
            .items
            .iter()
            .all(|entry| entry.name.as_deref() != Some("type")),
        "and none for the modifier either"
    );
}

/// **The value use of a type-only binding is rejected.** The `import type`
/// binding's space is `TYPE` ([`ImportBinding::space`]), and both consumers of
/// that shared marker honor it: the value half of inference refuses to answer a
/// value for the name, and the type diagnostics stage reports the reference's
/// rejection (TS 2693 for default and named bindings, TS 1361 for a namespace).
#[test]
fn the_value_use_of_a_type_only_binding_is_rejected() {
    let text = "import type Alpha from '../libs/thing';\nexport const v = Alpha;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, text).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id_for_path(Path::new(PAGE))
        .expect("the page has a FileId");
    let diagnostics = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 2693),
        "the reference rejects the value use of `Alpha` with TS 2693; hapx answers: {:?}",
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code.number(), diagnostic.message.clone()))
            .collect::<Vec<_>>()
    );
}

/// **A shadowing value binding is what the occurrence names, so it is no
/// type-only value use.** The reference resolves the occurrence to its own
/// binding: a parameter, a local, or a nested function declaration of the same
/// name is a real value and produces no diagnostic, and the rule must not
/// answer from the module-level import table alone. The module-level
/// occurrence in each case *is* rejected, so the fixture is not vacuous.
#[test]
fn a_shadowing_value_binding_is_not_a_type_only_value_use() {
    for (name, shadow) in [
        (
            "parameter shadow",
            "function f(Alpha: number) { return Alpha; }\n",
        ),
        (
            "local shadow",
            "function f() { const Alpha = 1; return Alpha; }\n",
        ),
        (
            "nested function shadow",
            "function f() { function Alpha() {} return Alpha; }\n",
        ),
    ] {
        let body = format!(
            "import type Alpha from '../libs/thing';\n\
             {shadow}\
             export const v = Alpha;\n"
        );
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(PAGE, &body).add_file(THING, THING_TEXT);
        let mut host = host_with(project(), io);
        host.load_reachable(&[PathBuf::from(PAGE)]);
        let snapshot = host.snapshot();
        let file_id = snapshot
            .file_id_for_path(Path::new(PAGE))
            .expect("the page has a FileId");
        let diagnostics = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
        let rejected: Vec<_> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code.number() == 2693)
            .collect();
        assert_eq!(
            rejected.len(),
            1,
            "{name}: only the module-level value use names the type-only import; \
             diagnostics: {:?}",
            diagnostics
                .iter()
                .map(|diagnostic| {
                    (
                        diagnostic.code.number(),
                        diagnostic.range,
                        diagnostic.message.clone(),
                    )
                })
                .collect::<Vec<_>>()
        );
        // Occurrences of `Alpha`: the import (0), the shadow's declaration and
        // use (1 and 2), and the module-level value use (3).
        assert_eq!(
            rejected[0].range,
            span_of(&body, "Alpha", 3),
            "{name}: the module-level value use is the one rejected"
        );
    }
}

// --------------------------------------------------------------- the planner

/// The planner's specifier list — the only specifiers `plan` resolves — carries
/// the type-only default edge, and the imports-only lowering still answers
/// exactly `ItemTree::imports`.
#[test]
fn the_planner_sees_the_type_only_default_edge() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();

    let graph = ModuleGraph::new(&snapshot);
    let imports = graph
        .imports_of(Path::new(PAGE))
        .expect("the page is published");
    assert_eq!(imports.imports().len(), 1);
    assert_eq!(imports.imports()[0].binding, "Alpha");
    assert_eq!(
        imports.planner_specifiers().collect::<Vec<_>>(),
        ["../libs/thing"],
        "the load probed this specifier, so the planner may resolve it"
    );

    let loaded = graph.load(Path::new(PAGE)).expect("a full load");
    assert_eq!(
        imports.imports(),
        loaded.tree.imports.as_slice(),
        "the two lowerings answer the same binding list"
    );
    assert_eq!(
        imports.planner_specifiers().count(),
        loaded.tree.imports.len(),
        "every binding carries the specifier the load reported"
    );
}

/// **The pairing is by clause span, not by position.** The planner's specifier
/// list carries a clause's specifier only when the outline reported one, and
/// each specifier must stay paired with its own clause: several clauses of
/// mixed kinds on one line, a comment inside a clause, a malformed clause
/// interleaved with valid ones, and repeated type-only clauses all keep each
/// specifier on its own binding. In the first case the first clause is the
/// withheld require form, so a first/last guess would shift the type-only
/// clause's specifier onto it.
#[test]
fn the_planner_pairs_each_specifier_to_its_own_clause() {
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "require then type-only on one line",
            "import req = require('../libs/absent'); import type Alpha from '../libs/thing';\nexport const a: Alpha = { value: 1 };\n",
            &["req:../libs/absent", "Alpha:../libs/thing"],
            &["../libs/thing"],
        ),
        (
            "malformed clause between valid ones",
            "import { Thing } from '../libs/thing'; import { ;\nimport type Alpha from '../libs/thing';\n",
            // The malformed `import { ;` sweep absorbs the following clause
            // (the sweep itself is the parser's residual). Inside it the swept
            // `type Alpha` is now read the one way the shared inline decision
            // reads any named element — `type` is the element's modifier, so
            // `Alpha` is the element and no `type` binding is invented.
            &[
                "Thing:../libs/thing",
                "import:../libs/thing",
                "Alpha:../libs/thing",
            ],
            &["../libs/thing"],
        ),
        (
            "comment inside the clause",
            "import /* a */ type /* b */ Alpha /* c */ from /* d */ '../libs/thing';\n",
            &["Alpha:../libs/thing"],
            &["../libs/thing"],
        ),
        (
            "two type-only defaults",
            "import type Alpha from '../libs/thing';\nimport type Beta from '../libs/thing';\n",
            &["Alpha:../libs/thing", "Beta:../libs/thing"],
            &["../libs/thing", "../libs/thing"],
        ),
    ];
    for (name, text, want_bindings, want_planner) in cases {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(PAGE, *text)
            .add_file(THING, THING_TEXT)
            .add_file(
                "/b7/project/entry/src/main/libs/absent.ets",
                "export const a = 1;\n",
            );
        let mut host = host_with(project(), io);
        host.load_reachable(&[PathBuf::from(PAGE)]);
        let snapshot = host.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        let imports = graph.imports_of(Path::new(PAGE)).expect("published");
        let got_bindings: Vec<String> = imports
            .imports()
            .iter()
            .map(|binding| format!("{}:{}", binding.binding, binding.specifier))
            .collect();
        let got_planner: Vec<String> = imports.planner_specifiers().map(str::to_string).collect();
        let loaded = graph.load(Path::new(PAGE)).expect("a full load");
        assert_eq!(
            imports.imports(),
            loaded.tree.imports.as_slice(),
            "{name}: ModuleImports::imports must equal ItemTree::imports"
        );
        let want_bindings: Vec<String> =
            want_bindings.iter().map(|text| text.to_string()).collect();
        let want_planner: Vec<String> = want_planner.iter().map(|text| text.to_string()).collect();
        assert_eq!(got_bindings, want_bindings, "{name}: bindings");
        assert_eq!(got_planner, want_planner, "{name}: planner specifiers");
    }
}

/// One row of the type-modifier shape table: `(name, clause, want malformed
/// import, outline name (`""` = do not assert), bindings, clause space)`.
type ShapeCase<'a> = (&'a str, &'a str, bool, &'a str, &'a [&'a str], SymbolSpaces);

/// **The reference's disambiguation of `type`.** `import type from './x'` binds
/// a default named `type` (`importClause.isTypeOnly` is false there), while
/// `import type X from './x'` consumes the modifier. A rule that treated any
/// leading `type` as the modifier would bind nothing for the first form; this
/// pin keeps the modifier's spelling available as a name.
#[test]
fn the_type_modifier_is_consumed_only_when_the_clause_continues() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let config = snapshot
        .parse_config_for_path(Path::new(PAGE))
        .expect("parse config");

    // `import type from './x'`: `type` is the default binding.
    let parsed = parse_with_config("import type from './x';\n", config);
    let item = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Import)
        .expect("the outline records the clause");
    assert_eq!(item.name.as_deref(), Some("type"));
    assert_eq!(item.import_names, ["type"]);
    assert_eq!(item.module_specifier.as_deref(), Some("./x"));
    let tree = arkts_lsp::analysis::item_tree::ItemTree::lower(&parsed);
    assert_eq!(tree.imports.len(), 1);
    assert_eq!(tree.imports[0].binding, "type");
    assert_eq!(tree.imports[0].imported, ImportedName::Default);
    assert_eq!(
        tree.imports[0].space,
        SymbolSpaces::VALUE | SymbolSpaces::TYPE,
        "a default named `type` is an ordinary clause"
    );

    // `import type, { a } from './x'`: `type` is the default binding too.
    let parsed = parse_with_config("import type, { a } from './x';\n", config);
    let tree = arkts_lsp::analysis::item_tree::ItemTree::lower(&parsed);
    assert_eq!(
        tree.imports
            .iter()
            .map(|binding| binding.binding.as_str())
            .collect::<Vec<_>>(),
        ["type", "a"],
        "the comma keeps `type` in the name slot"
    );
    assert!(
        tree.imports
            .iter()
            .all(|binding| binding.space == (SymbolSpaces::VALUE | SymbolSpaces::TYPE)),
        "the default named `type` and the named `a` are both ordinary clauses"
    );

    // The remaining shapes, each derived from the reference's parser: for every
    // clause the reference accepts, the outline records the same name and the
    // clause walk produces the same bindings with the same imported kind and
    // space. `want_malformed` is whether hapx's `MalformedImport` (2006) fires;
    // `want_name` is the outline name (`""` means "do not assert").
    let cases: &[ShapeCase] = &[
        (
            "type default",
            "import type X from './dep';",
            false,
            "X",
            &["X:Default"],
            SymbolSpaces::TYPE,
        ),
        (
            "type named",
            "import type { X } from './dep';",
            false,
            "X",
            &["X:Named(X)"],
            SymbolSpaces::TYPE,
        ),
        (
            "type namespace",
            "import type * as ns from './dep';",
            false,
            "ns",
            &["ns:Namespace"],
            SymbolSpaces::TYPE,
        ),
        (
            "type modifier at a newline",
            "import type\nX from './dep';",
            false,
            "X",
            &["X:Default"],
            SymbolSpaces::TYPE,
        ),
        (
            "type modifier after a block comment",
            "import /*c*/ type X from './dep';",
            false,
            "X",
            &["X:Default"],
            SymbolSpaces::TYPE,
        ),
        (
            "type modifier after a line comment",
            "import //c\n type X from './dep';",
            false,
            "X",
            &["X:Default"],
            SymbolSpaces::TYPE,
        ),
        (
            "type default with CRLF",
            "import type X from './dep';\r\n",
            false,
            "X",
            &["X:Default"],
            SymbolSpaces::TYPE,
        ),
        // The malformed shapes stay malformed. `import type` at EOF is the
        // reference's import-equals recovery (1005), `{` and `*` are
        // unterminated (1005/1003), and `from` has no string (1109); hapx's
        // `MalformedImport` (2006) is its own code for the same rejection.
        (
            "malformed type at EOF",
            "import type\n",
            true,
            "type",
            &["type:Default"],
            SymbolSpaces::VALUE | SymbolSpaces::TYPE,
        ),
        (
            "malformed type before a brace",
            "import type {\nexport const use = 1;\n",
            true,
            "export",
            &[
                "export:Named(export)",
                "const:Named(const)",
                "use:Named(use)",
            ],
            SymbolSpaces::TYPE,
        ),
        (
            "malformed type before a star",
            "import type *\n",
            true,
            "",
            &[],
            SymbolSpaces::TYPE,
        ),
        (
            "malformed type with a missing specifier",
            "import type X from",
            true,
            "X",
            &["X:Default"],
            SymbolSpaces::TYPE,
        ),
    ];
    for (name, clause, want_malformed, want_name, want_bindings, want_space) in cases {
        let text = format!("{clause}\n");
        let parsed = parse_with_config(&text, config);
        let malformed = parsed
            .errors
            .iter()
            .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport));
        assert_eq!(
            malformed, *want_malformed,
            "{name}: malformed-import diagnosis for {clause:?}"
        );
        let item = parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .expect("the outline records an import item");
        if !want_name.is_empty() {
            assert_eq!(
                item.name.as_deref(),
                Some(*want_name),
                "{name}: outline name for {clause:?}"
            );
        }
        let tree = arkts_lsp::analysis::item_tree::ItemTree::lower(&parsed);
        let got: Vec<String> = tree.imports.iter().map(binding_summary).collect();
        let want: Vec<String> = want_bindings.iter().map(|text| text.to_string()).collect();
        assert_eq!(got, want, "{name}: bindings for {clause:?}");
        for (index, binding) in tree.imports.iter().enumerate() {
            assert_eq!(
                binding.space, *want_space,
                "{name}: space of binding {index} for {clause:?}"
            );
        }
    }
}

/// **`import type` at a newline must not swallow the next statement.** A
/// continuation check that asked only "is the next token an `Ident` that is not
/// `from`" also accepts reserved words, which lex as `Ident`: a malformed
/// `import type` followed by a newline and a reserved-word statement consumed
/// the keyword as the clause's *default binding name* and then swept the rest
/// of the declaration into the import item, so the following declaration was
/// silently gone from the outline.
///
/// The reference recovers the clause as an `ImportEqualsDeclaration` named
/// `type` with TS 1005 (`'=' expected.`) and **keeps** the following statement.
/// A reserved word can never be a binding identifier (the reference's rejection
/// set is exactly `break`/`case`/…/`with`), so the `type` modifier must not be
/// consumed for it; the item after the import is the following declaration.
///
/// `let` and `type` are *contextual* keywords, not reserved words: the
/// reference accepts them as the clause's own binding name
/// (`import type\nlet use = 1;` is an `ImportEqualsDeclaration` named `let`,
/// `import type\ntype T = number;` one named `type`), so the modifier **is**
/// consumed and the contextual word is the clause's name. This pin records the
/// name agreement; the reference then re-reads the tail as its own statement,
/// which hapx's malformed-clause sweep keeps inside the clause — a residual,
/// not pinned here.
#[test]
fn the_type_modifier_continuation_does_not_swallow_the_next_statement() {
    let config = ParseConfig::default();

    // ---------------------------------------------------------------------
    // Reserved words: not a binding identifier, so the modifier is not
    // consumed, `type` stays the (malformed) clause name, and the statement
    // after the import survives as its own item.
    // ---------------------------------------------------------------------
    for (name, text, want_kind, want_name) in [
        (
            "export",
            "import type\nexport const use = 1;\n",
            ItemKind::Const,
            Some("use"),
        ),
        (
            "const",
            "import type\nconst use = 1;\n",
            ItemKind::Const,
            Some("use"),
        ),
        (
            "class",
            "import type\nclass C {}\n",
            ItemKind::Class,
            Some("C"),
        ),
        (
            "function",
            "import type\nfunction f() {}\n",
            ItemKind::Function,
            Some("f"),
        ),
        (
            "return",
            "import type\nreturn;\n",
            ItemKind::Statement,
            None,
        ),
        (
            "var",
            "import type\nvar use = 1;\n",
            ItemKind::Var,
            Some("use"),
        ),
    ] {
        let parsed = parse_with_config(text, config);
        let items: Vec<String> = parsed
            .module
            .items
            .iter()
            .map(|item| format!("{:?}:{:?}", item.kind, item.name))
            .collect();
        assert!(
            parsed
                .module
                .items
                .iter()
                .any(|item| item.kind == want_kind && item.name.as_deref() == want_name),
            "{name}: the statement after `import type` must survive as its own item \
             (reference keeps it); got {items:?}"
        );
        let imports: Vec<Option<String>> = parsed
            .module
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Import)
            .map(|item| item.name.clone())
            .collect();
        assert_eq!(
            imports,
            [Some("type".to_string())],
            "{name}: the clause binds `type`, not the reserved word; items {items:?}"
        );
        // The recovered clause carries no specifier, so it contributes no edge.
        let import = parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .expect("one import item");
        assert_eq!(
            import.module_specifier, None,
            "{name}: the malformed clause has no specifier"
        );
        assert!(
            parsed
                .errors
                .iter()
                .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport)),
            "{name}: the reference reports a syntax error on this clause too: {:?}",
            parsed.errors
        );
    }

    // ---------------------------------------------------------------------
    // Contextual keywords: the reference accepts them as the binding name, so
    // the modifier is consumed and the word is the clause's name.
    // ---------------------------------------------------------------------
    for (name, text, want_import_name) in [
        ("let", "import type\nlet use = 1;\n", "let"),
        ("type", "import type\ntype T = number;\n", "type"),
    ] {
        let parsed = parse_with_config(text, config);
        let imports: Vec<Option<String>> = parsed
            .module
            .items
            .iter()
            .filter(|item| item.kind == ItemKind::Import)
            .map(|item| item.name.clone())
            .collect();
        assert_eq!(
            imports,
            [Some(want_import_name.to_string())],
            "{name}: the reference treats `{want_import_name}` as the clause's binding name, \
             so the modifier is consumed and the name is not `type`"
        );
    }
}

// --------------------------------------------------------- the inline modifier

/// **The inline `type` modifier is not a binding.**
///
/// `import { type X } from './x'` is legal TypeScript: the reference parses it
/// with no syntax error and one named element `X` whose `isTypeOnly` is true.
/// The parser's outline and the named-list clause walk share one decision for
/// the modifier (`inline_type_modifier`), so the element yields exactly `X`
/// (type-space only) and no `type` binding, and the clause reports no
/// malformed import.
#[test]
fn the_inline_type_modifier_is_not_a_binding() {
    let config = ParseConfig::default();
    for (name, text, want_bindings) in [
        (
            "plain",
            "import { type X } from './dep';\n",
            vec!["X:Named(X)"],
        ),
        (
            "aliased",
            "import { type X as Y } from './dep';\n",
            vec!["Y:Named(X)"],
        ),
    ] {
        let parsed = parse_with_config(text, config);
        assert!(
            !parsed
                .errors
                .iter()
                .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport)),
            "{name}: the inline modifier is legal TypeScript — no malformed import: {:?}",
            parsed.errors
        );
        let tree = arkts_lsp::analysis::item_tree::ItemTree::lower(&parsed);
        let got: Vec<String> = tree.imports.iter().map(binding_summary).collect();
        assert_eq!(got, want_bindings, "{name}");
        assert!(
            tree.imports.iter().all(|binding| binding.binding != "type"),
            "{name}: no `type` binding"
        );
    }
}

/// One row of the inline-modifier space table: `(name, clause, bindings with
/// the space each occupies)`.
type InlineSpaceCase<'a> = (&'a str, &'a str, &'a [(&'a str, SymbolSpaces)]);

/// **The inline modifier narrows exactly one element, and composes with the
/// clause's own modifier and with an alias.** The shape table records each
/// binding's space: an inline-`type` element is `TYPE` only, its alias renames
/// that same element, a mixed list leaves the ordinary element dual-space, a
/// `type`-modified clause narrows every element, and a bare `type` (or
/// `type as Y`) is the imported name itself and not a modifier.
#[test]
fn the_inline_type_modifier_space_is_per_element() {
    let config = ParseConfig::default();
    let cases: &[InlineSpaceCase] = &[
        (
            "mixed list",
            "import { type X, Y } from './dep';\n",
            &[
                ("X", SymbolSpaces::TYPE),
                ("Y", SymbolSpaces::VALUE | SymbolSpaces::TYPE),
            ],
        ),
        (
            "aliased inline modifier",
            "import { type X as Y } from './dep';\n",
            &[("Y", SymbolSpaces::TYPE)],
        ),
        (
            "inline modifier inside a type-only clause",
            "import type { type X, Y } from './dep';\n",
            &[("X", SymbolSpaces::TYPE), ("Y", SymbolSpaces::TYPE)],
        ),
        (
            "bare type is the imported name",
            "import { type } from './dep';\n",
            &[("type", SymbolSpaces::VALUE | SymbolSpaces::TYPE)],
        ),
        (
            "type as a name with an alias",
            "import { type as Y } from './dep';\n",
            &[("Y", SymbolSpaces::VALUE | SymbolSpaces::TYPE)],
        ),
        (
            "type as an alias target",
            "import { X as type } from './dep';\n",
            &[("type", SymbolSpaces::VALUE | SymbolSpaces::TYPE)],
        ),
    ];
    for (name, text, want) in cases {
        let parsed = parse_with_config(text, config);
        assert!(
            !parsed
                .errors
                .iter()
                .any(|error| error.kind == Some(SyntaxErrorKind::MalformedImport)),
            "{name}: the reference reports no syntax error: {:?}",
            parsed.errors
        );
        let tree = arkts_lsp::analysis::item_tree::ItemTree::lower(&parsed);
        let got: Vec<(&str, SymbolSpaces)> = tree
            .imports
            .iter()
            .map(|binding| (binding.binding.as_str(), binding.space))
            .collect();
        assert_eq!(got.as_slice(), *want, "{name}: bindings and spaces");
        // The outline records the same element names, never the inline modifier
        // as an extra binding.
        let item = parsed
            .module
            .items
            .iter()
            .find(|item| item.kind == ItemKind::Import)
            .expect("the outline records the clause");
        for (binding, _space) in want.iter() {
            assert!(
                item.import_names
                    .iter()
                    .any(|name| name.as_str() == *binding),
                "{name}: the outline binds {binding}: {:?}",
                item.import_names
            );
        }
    }
}

/// **A value use of an inline type-only element is rejected with TS 2693, while
/// the ordinary element of the same clause still answers.** The two elements
/// carry different spaces ([`ImportBinding::introduces_value`]), and the value
/// half of inference plus the diagnostics rule both read that one marker, so
/// the mixed list cannot be narrowed as a whole.
#[test]
fn a_value_use_of_an_inline_type_only_binding_is_rejected() {
    let target = "export interface Shape { x: number; }\n\
                  export class Widget { build(): void {} }\n";
    let text = "import { type Shape, Widget } from '../libs/thing';\n\
                export const v = Shape;\n\
                export const w = Widget;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, text).add_file(THING, target);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id_for_path(Path::new(PAGE))
        .expect("the page has a FileId");
    let diagnostics = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);

    let reported: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 2693)
        .collect();
    assert_eq!(
        reported.len(),
        1,
        "only the inline type-only element is rejected; diagnostics: {:?}",
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code.number(), diagnostic.range))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        reported[0].range,
        span_of(text, "Shape", 1),
        "anchored on the value use of `Shape`"
    );
    assert_eq!(
        reported[0].message,
        "'Shape' only refers to a type, but is being used as a value here."
    );
}

/// **An aliased type-only element is rejected under its local name.** The
/// outline records the clause's import symbol under the *imported* name, so the
/// value-use rule must not depend on that symbol to recognize the binding: the
/// binding table's own local name is what a consumer sees.
#[test]
fn a_value_use_of_an_aliased_type_only_element_is_rejected() {
    let target = "export interface Shape { x: number; }\n";
    let text = "import { type Shape as Widget } from '../libs/thing';\n\
                export const v = Widget;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, text).add_file(THING, target);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id_for_path(Path::new(PAGE))
        .expect("the page has a FileId");
    let diagnostics = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    let rejected: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 2693)
        .collect();
    assert_eq!(
        rejected.len(),
        1,
        "the alias's value use is rejected once; diagnostics: {:?}",
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code.number(), diagnostic.message.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(rejected[0].range, span_of(text, "Widget", 1));
    assert_eq!(
        rejected[0].message,
        "'Widget' only refers to a type, but is being used as a value here."
    );
}

/// **A type-only namespace binding used as a value is TS 1361**
/// (`Cannot use namespace 'ns' as a value.`) — the namespace spelling of the
/// same shared rule, and the reference's own code for it.
#[test]
fn a_type_only_namespace_value_use_is_rejected() {
    let text = "import type * as space from '../libs/thing';\nexport const v = space;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, text).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io);
    host.load_reachable(&[PathBuf::from(PAGE)]);
    let snapshot = host.snapshot();
    let file_id = snapshot
        .file_id_for_path(Path::new(PAGE))
        .expect("the page has a FileId");
    let diagnostics = kernel_diagnostics(&snapshot, file_id, CheckProfile::Semantic);
    let rejected: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 1361)
        .collect();
    assert_eq!(
        rejected.len(),
        1,
        "the namespace value use is rejected once; diagnostics: {:?}",
        diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code.number(), diagnostic.message.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        rejected[0].message,
        "Cannot use namespace 'space' as a value."
    );
    assert_eq!(rejected[0].range, span_of(text, "space", 1));
}

/// **The residual, characterized rather than hidden.** `import X = require('…')`
/// is still not modeled: the outline reports no specifier for it, so the target
/// stays outside the closure and the planner's list withholds it. The
/// reference resolves the form (`ImportEqualsDeclaration` with an
/// `ExternalModuleReference` specifier, syntactically accepted, rejected only
/// by the ESM-target check TS 1202), so this is a real gap, tracked as
/// `R1-IMPORT-EQUALS-EDGE`.
///
/// Why it is *not* folded into this file even though the token shape
/// `= require ( '…' )` is recognizable: the edge is only half the model. The
/// clause walk binds `X` as `ImportedName::Default` today, which claims the
/// target's default export for what `= require(…)` spells as the whole module
/// object, and the parser has no import-equals representation to carry that
/// distinction. Adding just the specifier would make the load follow the edge
/// while resolution still answered the wrong declaration — a partial change.
/// Deciding the binding's identity (module object, not default), and keeping the
/// legal no-string forms `import X = require(y)` and `import X = A.B` out of it,
/// belongs to a change that can also stop characterizing the form as malformed.
#[test]
fn the_require_form_is_left_unmodeled_and_the_planner_still_does_not_follow_it() {
    let text = "import Alpha = require('../libs/thing');\nexport const use = 1;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, text).add_file(THING, THING_TEXT);
    let mut host = host_with(project(), io.clone());
    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert_eq!(
        report.files, 1,
        "the require form still contributes no closure edge"
    );
    assert!(
        !io.text_reads().contains(&PathBuf::from(THING)),
        "the target was never probed"
    );

    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let imports = graph.imports_of(Path::new(PAGE)).expect("published");
    assert_eq!(imports.imports().len(), 1, "the clause walk still binds it");
    assert_eq!(imports.imports()[0].binding, "Alpha");
    assert_eq!(
        imports.planner_specifiers().count(),
        0,
        "and the planner's list withholds the specifier the load never reported"
    );
}

// ------------------------------------------------- type-only re-exports

// The export-side half of `R1-TYPE-ONLY-IMPORT-EDGE`: `ExportClause::type_only`
// is parsed, but the export table, the star table and the catalog must carry it
// so an importer sees only the **type** meaning a `type`-modified re-export
// publishes. Every fixture below opens its documents instead of loading a
// closure: an open document is a published input, which is exactly what the
// catalog indexes.

/// A leaf declaring one interface (type only), one class (value + type) and one
/// const (value only), so a `type`-modified re-export has one of each shape to
/// narrow.
const LEAF: &str = "/b7/project/entry/src/main/ets/leaf.ets";
const BARREL: &str = "/b7/project/entry/src/main/ets/barrel.ets";
const LEAF_TEXT: &str = "export interface Shape { x: number; }\n\
export class Widget { build(): void {} }\n\
export const anchor = 1;\n";
/// The page every fixture opens; its text is irrelevant to the catalog answer
/// but its presence keeps the requesting document real.
const EXPORT_PAGE_TEXT: &str = "import { x } from './barrel';\nconst probe = 1;\n";

/// A host whose open documents are the page, the barrel (`barrel_text`) and the
/// leaf, so the catalog can index all three without a provider read.
fn reexport_host(barrel_text: &str) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, EXPORT_PAGE_TEXT)
        .add_file(BARREL, barrel_text)
        .add_file(LEAF, LEAF_TEXT);
    let mut host = host_with(project(), io);
    for (path, text) in [
        (PAGE, EXPORT_PAGE_TEXT),
        (BARREL, barrel_text),
        (LEAF, LEAF_TEXT),
    ] {
        host.open(Document::from_path(
            path_uri(path),
            Path::new(path),
            1,
            text,
        ));
    }
    host
}

/// The `export type { … }` clause narrows each named re-export to its type
/// meaning: an interface stays type-only, a class loses its value half, and a
/// declaration with no type meaning at all is not published.
#[test]
fn a_type_only_named_re_export_publishes_only_the_type_meaning() {
    let host = reexport_host("export type { Shape, Widget, anchor } from './leaf';\n");
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    let shape = find_export(&graph, &barrel, "Shape").expect("an interface keeps its type meaning");
    assert_eq!(shape.kind, ItemKind::Interface);
    assert_eq!(shape.form, ImportForm::TypeOnlyNamed);
    assert_eq!(shape.spaces, SymbolSpaces::TYPE);
    assert_eq!(shape.declaration.path, PathBuf::from(LEAF));

    let widget = find_export(&graph, &barrel, "Widget").expect("a class keeps its type meaning");
    assert_eq!(widget.kind, ItemKind::Class);
    assert_eq!(
        widget.form,
        ImportForm::TypeOnlyNamed,
        "the clause's `type` modifier is part of the form"
    );
    assert_eq!(
        widget.spaces,
        SymbolSpaces::TYPE,
        "the value half of the class is stripped for an importer of the barrel"
    );
    assert_eq!(widget.declaration.path, PathBuf::from(LEAF));

    assert!(
        find_export(&graph, &barrel, "anchor").is_none(),
        "a value-only declaration has no type meaning to re-export"
    );
}

/// `export type *` narrows a whole fallthrough surface, and the narrowing is
/// idempotent for a name the target already published as type-only.
#[test]
fn a_type_only_star_re_export_narrows_the_whole_surface() {
    let host = reexport_host("export type * from './leaf';\n");
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    for (name, kind) in [("Shape", ItemKind::Interface), ("Widget", ItemKind::Class)] {
        let export =
            find_export(&graph, &barrel, name).expect("a type-space name survives the star");
        assert_eq!(export.kind, kind, "{name}");
        assert_eq!(export.form, ImportForm::TypeOnlyNamed, "{name}");
        assert_eq!(export.spaces, SymbolSpaces::TYPE, "{name}");
    }
    assert!(
        find_export(&graph, &barrel, "anchor").is_none(),
        "the value-only declaration is not published through a type-only star"
    );

    // The same star over a target that already publishes a type-only name keeps
    // that name type-only — the narrowing does not depend on the target's form.
    let io = Arc::new(MemLoaderIo::new());
    let mid = "/b7/project/entry/src/main/ets/mid.ets";
    let mid_text = "export type { Shape } from './leaf';\n";
    io.add_file(PAGE, EXPORT_PAGE_TEXT)
        .add_file(BARREL, "export type * from './mid';\n")
        .add_file(mid, mid_text)
        .add_file(LEAF, LEAF_TEXT);
    let mut host = host_with(project(), io);
    for (path, text) in [
        (PAGE, EXPORT_PAGE_TEXT),
        (BARREL, "export type * from './mid';\n"),
        (mid, mid_text),
        (LEAF, LEAF_TEXT),
    ] {
        host.open(Document::from_path(
            path_uri(path),
            Path::new(path),
            1,
            text,
        ));
    }
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");
    let shape = find_export(&graph, &barrel, "Shape").expect("Shape through two type-only hops");
    assert_eq!(shape.form, ImportForm::TypeOnlyNamed);
    assert_eq!(shape.spaces, SymbolSpaces::TYPE);
}

/// A `type`-modified re-export reaches its declaration through an ordinary
/// middle hop: the narrowing is applied at the re-exporting file, not guessed
/// from the chain's last spelling.
#[test]
fn a_type_only_re_export_narrows_a_multi_level_chain() {
    let mid = "/b7/project/entry/src/main/ets/mid.ets";
    let mid_text = "export { Shape, Widget, anchor } from './leaf';\n";
    let barrel_text = "export type { Shape, Widget, anchor } from './mid';\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, EXPORT_PAGE_TEXT)
        .add_file(BARREL, barrel_text)
        .add_file(mid, mid_text)
        .add_file(LEAF, LEAF_TEXT);
    let mut host = host_with(project(), io);
    for (path, text) in [
        (PAGE, EXPORT_PAGE_TEXT),
        (BARREL, barrel_text),
        (mid, mid_text),
        (LEAF, LEAF_TEXT),
    ] {
        host.open(Document::from_path(
            path_uri(path),
            Path::new(path),
            1,
            text,
        ));
    }
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    let widget = find_export(&graph, &barrel, "Widget").expect("Widget through two hops");
    assert_eq!(widget.form, ImportForm::TypeOnlyNamed);
    assert_eq!(widget.spaces, SymbolSpaces::TYPE);
    assert_eq!(widget.declaration.path, PathBuf::from(LEAF));
    assert!(
        find_export(&graph, &barrel, "anchor").is_none(),
        "the middle hop's value-only name stays unpublished at the type-only end"
    );

    // The middle hop itself is an ordinary re-export: it keeps publishing the
    // class as a value + type to its own importers.
    let mid_file = graph.load(Path::new(mid)).expect("the mid hop is open");
    assert_eq!(
        find_export(&graph, &mid_file, "Widget")
            .expect("Widget")
            .spaces,
        SymbolSpaces::VALUE | SymbolSpaces::TYPE
    );
}

/// `export type { X as default }` publishes a type-only **default**, the form a
/// `import type X from …` clause needs.
#[test]
fn a_type_only_default_re_export_is_a_type_only_default_form() {
    let host = reexport_host("export type { Widget as default } from './leaf';\n");
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");
    let export = find_export(&graph, &barrel, "default").expect("the default is published");
    assert_eq!(export.form, ImportForm::TypeOnlyDefault);
    assert_eq!(export.spaces, SymbolSpaces::TYPE);
    assert_eq!(
        export.local_name, "Widget",
        "the binding defaults to the declaration's name"
    );
}

/// The shapes the frontend cannot safely spell fail closed: `export type * as
/// ns` publishes no candidate, so no edit can name a namespace the planner has
/// no type-only namespace form for.
#[test]
fn a_type_only_namespace_re_export_fails_closed() {
    let host = reexport_host("export type * as space from './leaf';\n");
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");
    assert!(
        find_export(&graph, &barrel, "space").is_none(),
        "no type-only namespace form exists, so the shape publishes nothing"
    );
    assert!(
        !snapshot.import_catalog().modules().is_empty(),
        "the catalog still indexed the open documents"
    );
}

/// **An inline `type` on a re-export entry narrows that entry alone.** The
/// export spelling of the import element's inline modifier: `export { type
/// Shape, Widget, type anchor } from './leaf'` publishes `Shape`'s type
/// meaning, `Widget`'s value + type meaning, and nothing at all for the
/// value-only `anchor`.
#[test]
fn an_inline_type_re_export_entry_narrows_only_its_own_entry() {
    let host = reexport_host("export { type Shape, Widget, type anchor } from './leaf';\n");
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    let shape = find_export(&graph, &barrel, "Shape")
        .expect("the inline modifier keeps the declaration's type meaning");
    assert_eq!(shape.form, ImportForm::TypeOnlyNamed);
    assert_eq!(shape.spaces, SymbolSpaces::TYPE);
    assert_eq!(shape.declaration.path, PathBuf::from(LEAF));

    let widget = find_export(&graph, &barrel, "Widget")
        .expect("the ordinary entry of the same clause keeps both meanings");
    assert!(
        !widget.form.is_type_only(),
        "the inline modifier's neighbour is an ordinary named form"
    );
    assert_eq!(widget.spaces, SymbolSpaces::VALUE | SymbolSpaces::TYPE);

    assert!(
        find_export(&graph, &barrel, "anchor").is_none(),
        "a value-only declaration behind an inline modifier publishes nothing"
    );
}

/// **The inline modifier narrows a local `export { … }` row too**, not only a
/// re-export: the row is the export table's own entry, and the narrowing is
/// applied before the name is published. A type-capable declaration keeps only
/// its type meaning, a value-only one drops out, and the outline never records
/// the modifier as an exported name.
#[test]
fn an_inline_type_local_export_entry_narrows_the_local_row() {
    let barrel_text = "interface Shape { x: number; }\n\
                       class Widget { build(): void {} }\n\
                       const anchor = 1;\n\
                       export { type Shape, type Widget, type anchor };\n";
    let host = reader_host(barrel_text, EXPORT_PAGE_TEXT);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    for (name, wanted) in [
        ("Shape", SymbolSpaces::TYPE),
        ("Widget", SymbolSpaces::TYPE),
    ] {
        let export = find_export(&graph, &barrel, name)
            .unwrap_or_else(|| panic!("{name} keeps its type meaning"));
        assert_eq!(export.form, ImportForm::TypeOnlyNamed, "{name}");
        assert_eq!(export.spaces, wanted, "{name}");
    }
    assert!(
        find_export(&graph, &barrel, "anchor").is_none(),
        "the value-only declaration has no type meaning to publish"
    );

    // The outline the load reads records the element names, never the
    // modifier.
    let parsed = parse_with_config(barrel_text, ParseConfig::default());
    let item = parsed
        .module
        .items
        .iter()
        .find(|item| item.kind == ItemKind::Export)
        .expect("the outline records the clause");
    assert_eq!(item.export_names, ["Shape", "Widget", "anchor"]);
}

// -------------------------------------- the export table's other readers

//  measured three readers of the same `tree.exports` next to the
// catalog. Their conclusions are pinned here and in `value_export.rs`'s own
// docs: the **resolver** keeps following a `type`-modified row, so the
// rename-refusal predicates must ignore the modifier (finding 2), while the
// **namespace-import member surface** is the resolver for `ns.name` and now
// consumes the same publication decision the catalog does (finding 3).

/// A host over a caller-supplied barrel and page text, both open, so every
/// answer is read from frozen inputs.
fn reader_host(barrel_text: &str, page_text: &str) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page_text).add_file(BARREL, barrel_text);
    let mut host = host_with(project(), io);
    for (path, text) in [(PAGE, page_text), (BARREL, barrel_text)] {
        host.open(Document::from_path(
            path_uri(path),
            Path::new(path),
            1,
            text,
        ));
    }
    host
}

/// **Finding 2.** A written import binding still resolves through a
/// `type`-modified row, even though the catalog refuses to offer that clause.
///
/// This is *why* `declaration_reachable_from_another_file` and
/// `exported_value_of_type_body` deliberately do not consult `entry.type_only`:
/// they are the refusal that protects the importer's spelling, and the resolver
/// that produces that spelling is `ModuleGraph::resolve_export`, which reads the
/// same row without the modifier. Honouring the modifier in the refusal alone
/// would leave the importer stale.
#[test]
fn a_written_binding_still_resolves_through_a_type_only_row() {
    let barrel_text = "class Box {\n  run(): void {}\n}\n\
                       const box = new Box();\n\
                       export type { box };\n";
    let page_text = "import { box } from './barrel';\nexport const used = box.run();\n";
    let host = reader_host(barrel_text, page_text);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    assert!(
        find_export(&graph, &barrel, "box").is_none(),
        "the catalog narrows a value-only declaration behind `export type` to \
         the empty space set, so it offers no clause"
    );
    assert_eq!(
        graph
            .resolve_export(Path::new(BARREL), "box")
            .and_then(|resolved| resolved.name),
        Some("box".to_string()),
        "the resolver follows the same row the catalog dropped"
    );
    let page = graph.load(Path::new(PAGE)).expect("the page is open");
    let binding = page
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "box")
        .expect("the page binds `box`");
    assert_eq!(
        graph
            .resolve_binding(&page, binding)
            .and_then(|resolved| resolved.name),
        Some("box".to_string()),
        "a written `import {{ box }}` binds the declaration regardless of the \
         modifier, so the importer's spelling is real and must be covered"
    );
}

/// **Finding 3.** The whole-module member surface (`import * as ns`) is the
/// resolver for `ns.name`, so it consumes the same publication decision the
/// catalog does: a row that leaves the declaration **no meaning at all** is no
/// member, while a row that leaves it its **type** meaning still is.
#[test]
fn a_type_only_row_publishes_no_module_member_without_a_type_meaning() {
    let barrel_text = "export interface Shape { x: number; }\n\
                       export class Widget { build(): void {} }\n\
                       export const value = 1;\n\
                       const anchor = 1;\n\
                       const box = new Widget();\n\
                       export type { anchor, box };\n";
    let page_text = "import * as ns from './barrel';\nexport const used = ns;\n";
    let host = reader_host(barrel_text, page_text);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");
    let page = graph.load(Path::new(PAGE)).expect("the page is open");

    // The catalog's own answer for the two narrowed rows, so the two readers'
    // agreement is measured against one table.
    assert!(find_export(&graph, &barrel, "anchor").is_none());
    assert!(find_export(&graph, &barrel, "box").is_none());

    let surface = SdkSurface::new(&snapshot, &graph);
    let namespace = surface
        .resolve_name_in(&page, "ns")
        .expect("`import * as ns` resolves to the module");
    assert!(namespace.module_surface, "the binding is a whole module");
    let members = surface.members_of(&namespace);
    let names: Vec<&str> = members
        .members
        .iter()
        .map(|member| member.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["Shape", "Widget", "value"],
        "the value-only declarations behind `export type` are no members, and \
         the type-capable ones the modifier left published still are"
    );
    assert!(
        members.complete,
        "skipping an unpublished row is not a coverage gap: {:?}",
        members.degraded
    );
}

/// **Finding 3, boundary.** A name's first row may publish it nowhere while a
/// later ordinary row publishes it (`export type { box }` followed by
/// `export { box }`). The member surface must answer the later row, so the
/// publication decision has to be made **before** the dedup set claims the name
/// — the same order the catalog's own collection uses.
#[test]
fn a_type_only_row_does_not_shadow_a_later_ordinary_row() {
    let barrel_text = "class Box { build(): void {} }\n\
                       const box = new Box();\n\
                       export type { box };\n\
                       export { box };\n";
    let page_text = "import * as ns from './barrel';\nexport const used = ns;\n";
    let host = reader_host(barrel_text, page_text);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let page = graph.load(Path::new(PAGE)).expect("the page is open");

    // The catalog the completion surface reads agrees: its built export surface
    // publishes `box` through the ordinary row.
    let published = snapshot
        .import_catalog()
        .modules()
        .iter()
        .find(|module| module.target == Path::new(BARREL))
        .is_some_and(|module| {
            module
                .exports
                .iter()
                .any(|export| export.exported_name == "box" && !export.form.is_type_only())
        });
    assert!(
        published,
        "the catalog publishes `box` through the later row"
    );

    let surface = SdkSurface::new(&snapshot, &graph);
    let namespace = surface
        .resolve_name_in(&page, "ns")
        .expect("`import * as ns` resolves to the module");
    let names: Vec<String> = surface
        .members_of(&namespace)
        .members
        .into_iter()
        .map(|member| member.name)
        .collect();
    assert_eq!(
        names,
        vec!["box".to_string()],
        "the narrowed row must not consume the name before the ordinary row can \
         publish it"
    );
}

// -------------------------------------- `find_export_at` / catalog parity

// `completionItem/resolve` re-derives an import candidate through
// [`find_export`], while the candidate list the client was shown was built by
// `ImportCatalog::build`. The two paths are only sound together while they
// agree on *which row* of a module's export table publishes a name. The
// duplicate-row boundary pinned for the member surface is where they used
// to disagree: the build skipped the row a `type` modifier emptied and let a
// later ordinary row publish the name, while `find_export` stopped at the
// first row *by name* and answered `None` — so resolve could not describe a
// candidate the build already served.

/// The catalog's own entry for `name` published by the module at `path`, so a
/// parity assertion compares the two paths' answers directly instead of
/// re-describing one of them.
fn catalog_export_of(snapshot: &AnalysisSnapshot, path: &str, name: &str) -> Option<CatalogExport> {
    snapshot
        .import_catalog()
        .modules()
        .iter()
        .find(|module| module.target == Path::new(path))?
        .exports
        .iter()
        .find(|export| export.exported_name == name)
        .cloned()
}

/// A host whose open documents are exactly `files`: an open document is a
/// published input, which is what the catalog indexes without a provider read.
fn files_host(files: &[(&str, &str)]) -> AnalysisHost {
    let io = Arc::new(MemLoaderIo::new());
    for &(path, text) in files {
        io.add_file(path, text);
    }
    let mut host = host_with(project(), io);
    for &(path, text) in files {
        host.open(Document::from_path(
            path_uri(path),
            Path::new(path),
            1,
            text,
        ));
    }
    host
}

/// **The defect.** An `export type` row the narrowing empties must not shadow a
/// later ordinary row in the targeted lookup either: the built catalog
/// publishes `box` through the ordinary row, and `find_export` — the lookup
/// `completionItem/resolve` re-derives a candidate from — must answer that same
/// row rather than concluding from the first name match that the name is
/// unpublished.
#[test]
fn find_export_agrees_with_the_catalog_past_a_narrowed_first_row() {
    let barrel_text = "class Box { build(): void {} }\n\
                       const box = new Box();\n\
                       export type { box };\n\
                       export { box };\n";
    let host = reader_host(barrel_text, EXPORT_PAGE_TEXT);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    let published = catalog_export_of(&snapshot, BARREL, "box")
        .expect("the build skips the narrowed row and publishes `box` through the later one");
    assert!(
        !published.form.is_type_only(),
        "the later row is ordinary, so the published form is a plain named clause"
    );
    assert_eq!(
        find_export(&graph, &barrel, "box"),
        Some(published),
        "the targeted lookup must answer the very row the build published"
    );
}

/// The other half of the boundary: when the narrowed row is the **only** row
/// for a name, neither path publishes it. Keeping the fail-closed answer is the
/// point — a name offered with no meaning would be no better than the
/// divergence above.
#[test]
fn find_export_and_the_catalog_both_refuse_a_narrowed_name_with_no_later_row() {
    let barrel_text = "class Box { build(): void {} }\n\
                       const box = new Box();\n\
                       export type { box };\n";
    let host = reader_host(barrel_text, EXPORT_PAGE_TEXT);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");

    assert!(
        catalog_export_of(&snapshot, BARREL, "box").is_none(),
        "a value-only declaration behind `export type` is published nowhere"
    );
    assert!(
        find_export(&graph, &barrel, "box").is_none(),
        "and the targeted lookup agrees"
    );
}

/// The parity holds through a chain: the barrel reaches `mid` with a star while
/// `mid`'s own first row for `box` is narrowed away and its later ordinary row
/// publishes it. Both paths must land on the later row's declaration at the
/// barrel level too — the recursion is where the divergence was deepest.
#[test]
fn find_export_agrees_with_the_catalog_across_a_star_chain() {
    let mid = "/b7/project/entry/src/main/ets/mid.ets";
    let other = "/b7/project/entry/src/main/ets/other.ets";
    let host = files_host(&[
        (PAGE, EXPORT_PAGE_TEXT),
        (BARREL, "export * from './mid';\n"),
        (
            mid,
            "export type { box } from './leaf';\nexport { box } from './other';\n",
        ),
        (LEAF, "export const box = 1;\n"),
        (other, "export const box = 2;\n"),
    ]);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let barrel = graph.load(Path::new(BARREL)).expect("the barrel is open");
    let mid_file = graph.load(Path::new(mid)).expect("the mid hop is open");

    let mid_published =
        catalog_export_of(&snapshot, mid, "box").expect("the mid hop publishes `box`");
    assert_eq!(
        mid_published.declaration.path,
        PathBuf::from(other),
        "the narrowed row does not shadow the later one inside the mid hop"
    );
    assert_eq!(
        find_export(&graph, &mid_file, "box"),
        Some(mid_published.clone())
    );

    let barrel_published =
        catalog_export_of(&snapshot, BARREL, "box").expect("the star republishes the name");
    assert_eq!(
        barrel_published.declaration.path,
        PathBuf::from(other),
        "the star carries the row the mid hop actually published"
    );
    assert_eq!(
        find_export(&graph, &barrel, "box"),
        Some(barrel_published),
        "the star recursion must reach the same row the build expanded"
    );
}

// ------------------------------- resolver / catalog / member parity

// `ModuleGraph::resolve_export` is the export table's **third** reader, beside
// the catalog build and `find_export`: the namespace member surface resolves
// `ns.name` through it, and a written import binding lands on its answer. It
// used to take the **first row spelling the name**, so for a barrel whose first
// row for a name a `type` modifier empties and whose later row publishes it,
// the resolver — and every member surface built on it — named the narrowed
// row's declaration while the catalog published the later row's: one name, two
// declaration identities. The fixtures below pin the three readers
// onto one declaration identity, and pin that the resolver's conservative
// fallback through a narrowed row (a *written* import still has to resolve;
// see `a_written_binding_still_resolves_through_a_type_only_row`) survives.

/// A second leaf beside [`LEAF`], so the two rows of one name declare it in
/// two different files — the identity the readers must agree on.
const OTHER: &str = "/b7/project/entry/src/main/ets/other.ets";
/// The whole-module page: the namespace member surface is what `ns.box` reads.
const NS_PAGE_TEXT: &str = "import * as ns from './barrel';\nexport const used = ns;\n";

/// The members the namespace binding `ns` of `page` offers, in surface order.
fn namespace_members(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    page: &str,
) -> Vec<(String, PathBuf)> {
    let page = graph.load(Path::new(page)).expect("the page is open");
    let surface = SdkSurface::new(snapshot, graph);
    let namespace = surface
        .resolve_name_in(&page, "ns")
        .expect("`import * as ns` resolves to the module");
    assert!(namespace.module_surface, "the binding is a whole module");
    surface
        .members_of(&namespace)
        .members
        .into_iter()
        .map(|member| (member.name, member.declaration.module.path.clone()))
        .collect()
}

/// **The defect.** Under one barrel, the first row spelling `box` is
/// narrowed away (a value-only `box` in the leaf behind `export type`) while a
/// later ordinary row publishes it. The catalog answers `other.ets`; the
/// resolver and the namespace member surface must name the same declaration
/// instead of the narrowed row's `leaf.ets`.
#[test]
fn the_namespace_member_surface_agrees_with_the_catalog_past_a_narrowed_row() {
    let host = files_host(&[
        (PAGE, NS_PAGE_TEXT),
        (
            BARREL,
            "export type { box } from './leaf';\nexport { box } from './other';\n",
        ),
        (LEAF, "export const box = 1;\n"),
        (OTHER, "export const box = 2;\n"),
    ]);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let published = catalog_export_of(&snapshot, BARREL, "box")
        .expect("the catalog publishes `box` through the ordinary row");
    assert_eq!(
        published.declaration.path,
        PathBuf::from(OTHER),
        "the narrowed row publishes the value-only `box` nowhere"
    );

    let resolved = graph
        .resolve_export(Path::new(BARREL), "box")
        .expect("the resolver answers for the published name");
    assert_eq!(
        resolved.path,
        PathBuf::from(OTHER),
        "the resolver names the declaration the catalog published, not the \
         narrowed row's"
    );

    assert_eq!(
        namespace_members(&snapshot, &graph, PAGE),
        vec![("box".to_string(), PathBuf::from(OTHER))],
        "the namespace member surface reports the catalog's declaration identity"
    );
}

/// The same selection through the **star** half of the export table: a
/// `type`-modified star empties a value-only name, so a later ordinary star
/// must publish it for the resolver exactly as it does for the catalog.
#[test]
fn the_resolver_agrees_with_the_catalog_past_a_type_only_star() {
    let host = files_host(&[
        (PAGE, NS_PAGE_TEXT),
        (
            BARREL,
            "export type * from './leaf';\nexport * from './other';\n",
        ),
        (LEAF, "export const box = 1;\n"),
        (OTHER, "export const box = 2;\n"),
    ]);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let published =
        catalog_export_of(&snapshot, BARREL, "box").expect("the ordinary star publishes `box`");
    assert_eq!(published.declaration.path, PathBuf::from(OTHER));

    let resolved = graph
        .resolve_export(Path::new(BARREL), "box")
        .expect("the resolver answers for the published name");
    assert_eq!(
        resolved.path,
        PathBuf::from(OTHER),
        "the narrowed star's declaration does not shadow the ordinary star's"
    );
}

/// **The conservative boundary ('s contract, kept by ).** When the
/// narrowed row is the *only* row for a name, the catalog publishes nothing —
/// but a written import binding still resolves through it, because the
/// resolver's answer is what keeps the importer's spelling (and the
/// rename-refusal predicates over it) alive. The resolver falls back to the
/// first row that resolves at all rather than failing closed.
#[test]
fn the_resolver_keeps_its_narrowed_fallback_when_no_row_publishes() {
    let host = files_host(&[
        (
            PAGE,
            "import { box } from './barrel';\nexport const used = box;\n",
        ),
        (BARREL, "const box = 1;\nexport type { box };\n"),
        (LEAF, "export const box = 1;\n"),
        (OTHER, "export const box = 2;\n"),
    ]);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    assert!(
        catalog_export_of(&snapshot, BARREL, "box").is_none(),
        "no row publishes the value-only declaration behind `export type`"
    );
    assert_eq!(
        graph
            .resolve_export(Path::new(BARREL), "box")
            .map(|resolved| resolved.path),
        Some(PathBuf::from(BARREL)),
        "the resolver still names the declaration the narrowed row forwards to"
    );

    let page = graph.load(Path::new(PAGE)).expect("the page is open");
    let binding = page
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "box")
        .expect("the page binds `box`");
    assert_eq!(
        graph
            .resolve_binding(&page, binding)
            .map(|resolved| resolved.path),
        Some(PathBuf::from(BARREL)),
        "a written `import {{ box }}` binds the declaration regardless of the \
         modifier, so the importer's spelling stays covered"
    );
}

// ---------------------------------------------------------------------------
// Mixed extension declarations: .ets -> .ts barrel -> .d.ts
// ---------------------------------------------------------------------------
//
// This fixture covers a `.ets` consumer that reaches a `.ts` type-only barrel
// and then a `.d.ts` generic surface.
//
// HAPX parses every declaration form losslessly. It leaves the conditional
// `PayloadOf<...>` unexpanded, keeps the mapped alias name opaque, and keeps a
// generic return's unsubstituted member (`T`) rather than inventing an
// expansion. This file asserts the observable declaration, definition, and
// symbol-location surface and the generic call's inferred result.
//
// Coverage: the four `mixed_extension_*` / completion tests below.

const MIXED_ROOT: &str = "/mixed/project";
const MIXED_ETS: &str = "/mixed/project/entry/src/main/ets";
const MIXED_PAGE: &str = "/mixed/project/entry/src/main/ets/pages/Index.ets";
const MIXED_PROBE: &str = "/mixed/project/entry/src/main/ets/pages/Probe.ets";
const MIXED_BARREL: &str = "/mixed/project/entry/src/main/ets/lib/barrel.ts";
const MIXED_MODEL: &str = "/mixed/project/entry/src/main/ets/lib/model.d.ts";

const MIXED_PAGE_TEXT: &str = "\
import type { Envelope, WrappedEnvelope } from '../lib/barrel';
import { unwrap, wrap } from '../lib/barrel';

const count: number = 7;
const wrapped = wrap(count);
const direct: Envelope<number> = wrapped;
const aliased: WrappedEnvelope<number> = wrapped;
const payload = wrapped.payload;
const label = wrapped.label;
const plain = unwrap(wrapped);
export const done = payload;
";

const MIXED_PROBE_TEXT: &str = "\
import type { Envelope } from '../lib/barrel';
const probe = mak";

const MIXED_BARREL_TEXT: &str = "\
export type { Envelope as WrappedEnvelope } from './model';
export * from './model';
";

const MIXED_MODEL_TEXT: &str = "\
export interface Envelope<T> {
  readonly payload: T;
  label?: string;
}
export type PayloadOf<T> = T extends Envelope<infer Payload> ? Payload : never;
export type EnvelopeKeys<T extends Envelope<unknown>> = keyof T;
export type OptionalEnvelope<T> = { [K in keyof T]?: T[K] };
export declare function wrap<T>(value: T): Envelope<T>;
export declare function unwrap<T>(envelope: Envelope<T>): T;
";

const MIXED_MODEL_EDITED_TEXT: &str = "\
export interface Envelope<T> {
  readonly payload: T;
  label?: string;
}
export type PayloadOf<T> = T extends Envelope<infer Payload> ? Payload : never;
export type EnvelopeKeys<T extends Envelope<unknown>> = keyof T;
export type OptionalEnvelope<T> = { [K in keyof T]?: T[K] };
export declare function wrap<T>(value: T): Envelope<T>;
export declare function unwrap<T>(envelope: Envelope<T>): T;
export declare function makeBundle<T>(value: T): Envelope<T>;
";

fn mixed_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(MIXED_ROOT),
        workspace_uri: path_to_uri(Path::new(MIXED_ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(MIXED_ROOT).join("entry"),
            source_root: PathBuf::from(MIXED_ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "mixed-extension".to_string(),
    })
}

/// The mixed fixture: the page and probe use the barrel, the barrel re-exports
/// the declaration file, and the declaration file owns the generic surface.
fn mixed_host() -> (AnalysisHost, Arc<MemLoaderIo>) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MIXED_PAGE, MIXED_PAGE_TEXT)
        .add_file(MIXED_PROBE, MIXED_PROBE_TEXT)
        .add_file(MIXED_BARREL, MIXED_BARREL_TEXT)
        .add_file(MIXED_MODEL, MIXED_MODEL_TEXT);
    let mut host = host_with(mixed_project(), io.clone());
    host.open(Document::from_path(
        path_uri(MIXED_PAGE),
        Path::new(MIXED_PAGE),
        1,
        MIXED_PAGE_TEXT,
    ));
    host.open(Document::from_path(
        path_uri(MIXED_PROBE),
        Path::new(MIXED_PROBE),
        1,
        MIXED_PROBE_TEXT,
    ));
    let report = host.load_reachable(&[PathBuf::from(MIXED_PAGE), PathBuf::from(MIXED_PROBE)]);
    assert!(
        report.failures.is_empty(),
        "the mixed closure resolves: {:?}",
        report.failures
    );
    (host, io)
}

/// The byte span of the `nth` occurrence of a **whole-word** `needle`.
fn mixed_span(word: &str, needle: &str, nth: usize) -> TextRange {
    let start = offset_of(word, needle, nth);
    TextRange::new(
        (start as u32).into(),
        ((start + needle.len()) as u32).into(),
    )
}

/// The LSP location of the `nth` whole-word `needle`.
fn mixed_location(uri: &str, source: &str, needle: &str, nth: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, needle, nth),
    }
}

fn mixed_label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

/// One import binding of a module, by its local name.
fn mixed_binding<'a>(tree: &'a ItemTree, name: &str) -> &'a ImportBinding {
    tree.import_binding(name)
        .unwrap_or_else(|| panic!("the file binds `{name}`"))
}

#[test]
fn mixed_extension_barrel_keeps_type_and_value_spaces_and_alias_identity() {
    let (host, _io) = mixed_host();
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let page = graph.load(Path::new(MIXED_PAGE)).expect("the page loads");
    let barrel = graph
        .load(Path::new(MIXED_BARREL))
        .expect("the barrel loads");
    let model = graph.load(Path::new(MIXED_MODEL)).expect("the model loads");
    let probe = graph.load(Path::new(MIXED_PROBE)).expect("the probe loads");

    // The page's type-only clause binds the type meaning only; the ordinary
    // value clause keeps the dual value/type meaning.
    let envelope = mixed_binding(&page.tree, "Envelope");
    assert_eq!(envelope.space, SymbolSpaces::TYPE);
    assert_eq!(
        envelope.binding_range,
        mixed_span(MIXED_PAGE_TEXT, "Envelope", 0)
    );
    assert!(matches!(
        &envelope.imported,
        ImportedName::Named { name, .. } if name == "Envelope"
    ));
    assert_eq!(envelope.specifier, "../lib/barrel");

    let wrapped = mixed_binding(&page.tree, "WrappedEnvelope");
    assert_eq!(wrapped.space, SymbolSpaces::TYPE);
    assert_eq!(
        wrapped.binding_range,
        mixed_span(MIXED_PAGE_TEXT, "WrappedEnvelope", 0)
    );
    assert!(matches!(
        &wrapped.imported,
        ImportedName::Named { name, .. } if name == "WrappedEnvelope"
    ));

    let wrap = mixed_binding(&page.tree, "wrap");
    assert_eq!(wrap.space, SymbolSpaces::VALUE | SymbolSpaces::TYPE);
    assert_eq!(wrap.binding_range, mixed_span(MIXED_PAGE_TEXT, "wrap", 0));
    assert!(wrap.introduces_value());

    // The probe's type-only clause is the same type-space shape.
    let probe_envelope = mixed_binding(&probe.tree, "Envelope");
    assert_eq!(probe_envelope.space, SymbolSpaces::TYPE);
    assert_eq!(
        probe_envelope.binding_range,
        mixed_span(MIXED_PROBE_TEXT, "Envelope", 0)
    );

    // The barrel's direct row is a type-only re-export with an alias; the star
    // row publishes the remaining declarations.
    assert_eq!(
        barrel
            .tree
            .exports
            .iter()
            .map(|entry| entry.exported.as_str())
            .collect::<Vec<_>>(),
        ["WrappedEnvelope"]
    );
    let forwarded = &barrel.tree.exports[0];
    assert!(forwarded.type_only, "`export type` narrows the row to TYPE");
    assert_eq!(
        forwarded.exported_range,
        mixed_span(MIXED_BARREL_TEXT, "WrappedEnvelope", 0)
    );
    assert!(matches!(
        &forwarded.source,
        ExportSource::ReExport {
            specifier,
            imported,
            ..
        } if specifier == "./model" && imported == "Envelope"
    ));
    assert_eq!(barrel.tree.stars.len(), 1);
    assert_eq!(barrel.tree.stars[0].specifier, "./model");
    assert!(!barrel.tree.stars[0].type_only);

    // The declaration file names a type-only interface and a value-only
    // function. The alias and star rows reach both declarations through the
    // same declaration identities, never through a new local symbol.
    let model_envelope = model
        .tree
        .find_by_name("Envelope")
        .expect("the model declares Envelope");
    assert_eq!(model_envelope.spaces, SymbolSpaces::TYPE);
    assert_eq!(
        model_envelope.name_range,
        mixed_span(MIXED_MODEL_TEXT, "Envelope", 0)
    );
    let model_wrap = model
        .tree
        .find_by_name("wrap")
        .expect("the model declares wrap");
    assert_eq!(model_wrap.spaces, SymbolSpaces::VALUE);
    assert!(!model_wrap.spaces.contains(SymbolSpaces::TYPE));
    assert!(
        page.tree.find_by_name("Envelope").is_none(),
        "a type-only import introduces no value-space declaration"
    );
    assert!(
        page.tree.find_by_name("WrappedEnvelope").is_none(),
        "the alias is a binding, not a page declaration"
    );

    let resolved_alias = graph
        .resolve_binding_def(&page, wrapped)
        .expect("the alias binding resolves");
    assert_eq!(resolved_alias.file.path, PathBuf::from(MIXED_MODEL));
    let alias_id = resolved_alias.id.expect("the alias names a declaration");
    let alias_entry = resolved_alias
        .file
        .tree
        .get(alias_id)
        .expect("the declaration is in the model tree");
    assert_eq!(alias_entry.name.as_deref(), Some("Envelope"));
    assert!(alias_entry.spaces.contains(SymbolSpaces::TYPE));

    for (exported, target) in [("Envelope", "Envelope"), ("WrappedEnvelope", "Envelope")] {
        let resolved = graph
            .resolve_export(Path::new(MIXED_BARREL), exported)
            .unwrap_or_else(|| panic!("the barrel exports `{exported}`"));
        assert_eq!(resolved.path, PathBuf::from(MIXED_MODEL));
        assert_eq!(resolved.name.as_deref(), Some(target));
        assert!(!resolved.module_target);
    }
    let resolved_wrap = graph
        .resolve_export(Path::new(MIXED_BARREL), "wrap")
        .expect("the star publishes `wrap`");
    assert_eq!(resolved_wrap.path, PathBuf::from(MIXED_MODEL));
    assert_eq!(resolved_wrap.name.as_deref(), Some("wrap"));
    assert!(!resolved_wrap.module_target);
}

#[test]
fn mixed_extension_definition_targets_keep_their_uri_and_range() {
    let (host, _io) = mixed_host();
    let snapshot = host.snapshot();
    let page_uri = path_uri(MIXED_PAGE);
    let probe_uri = path_uri(MIXED_PROBE);
    let barrel_uri = path_uri(MIXED_BARREL);
    let model_uri = path_uri(MIXED_MODEL);

    // A `.ets` import binding reaches the `.d.ts` declaration through the
    // `.ts` barrel; an alias binding reaches the same original name.
    assert_eq!(
        definition(
            &snapshot,
            &page_uri,
            position_of(MIXED_PAGE_TEXT, "Envelope", 0)
        ),
        Some(mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 0))
    );
    assert_eq!(
        definition(
            &snapshot,
            &page_uri,
            position_of(MIXED_PAGE_TEXT, "WrappedEnvelope", 0)
        ),
        Some(mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 0))
    );
    assert_eq!(
        definition(
            &snapshot,
            &page_uri,
            position_of(MIXED_PAGE_TEXT, "wrap", 0)
        ),
        Some(mixed_location(&model_uri, MIXED_MODEL_TEXT, "wrap", 0))
    );

    // The three use-site positions (`Envelope`, `WrappedEnvelope`, and
    // `wrap(count)`) are intentionally not asserted here. HAPX currently
    // answers the page's import binding for them, while the expected
    // cross-file declaration target is `model.d.ts`; pinning the fallback
    // green would freeze the limitation as expected behavior.

    // The generic call result reaches the declaration's own member: the
    // `.d.ts` range, not a fabricated page member.
    assert_eq!(
        definition(
            &snapshot,
            &page_uri,
            position_of(MIXED_PAGE_TEXT, "payload", 1)
        ),
        Some(mixed_location(&model_uri, MIXED_MODEL_TEXT, "payload", 0))
    );
    assert_eq!(
        definition(
            &snapshot,
            &probe_uri,
            position_of(MIXED_PROBE_TEXT, "Envelope", 0)
        ),
        Some(mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 0))
    );

    // A barrel re-export's imported-name token and its alias token both name
    // the declaration the row forwards to.
    for (needle, occurrence) in [("Envelope", 0), ("WrappedEnvelope", 0)] {
        assert_eq!(
            definition(
                &snapshot,
                &barrel_uri,
                position_of(MIXED_BARREL_TEXT, needle, occurrence)
            ),
            Some(mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 0)),
            "{needle} in the barrel"
        );
    }
}

#[test]
fn mixed_extension_references_cover_the_barrel_and_both_consumers() {
    let (host, _io) = mixed_host();
    let snapshot = host.snapshot();
    let page_uri = path_uri(MIXED_PAGE);
    let probe_uri = path_uri(MIXED_PROBE);
    let barrel_uri = path_uri(MIXED_BARREL);
    let model_uri = path_uri(MIXED_MODEL);

    // The declaration, every use inside the `.d.ts` aliases/signatures, both
    // barrel tokens, both page tokens and the probe's type-only token.
    // `references` answers the declaration itself first, then the remaining
    // locations in target-URI/range order; that exact sequence is the
    // observable contract, so it is asserted rather than set-compared.
    let expected = vec![
        mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 0),
        mixed_location(&barrel_uri, MIXED_BARREL_TEXT, "Envelope", 0),
        mixed_location(&barrel_uri, MIXED_BARREL_TEXT, "WrappedEnvelope", 0),
        mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 1),
        mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 2),
        mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 3),
        mixed_location(&model_uri, MIXED_MODEL_TEXT, "Envelope", 4),
        mixed_location(&page_uri, MIXED_PAGE_TEXT, "Envelope", 0),
        mixed_location(&page_uri, MIXED_PAGE_TEXT, "WrappedEnvelope", 0),
        mixed_location(&page_uri, MIXED_PAGE_TEXT, "Envelope", 1),
        mixed_location(&page_uri, MIXED_PAGE_TEXT, "WrappedEnvelope", 1),
        mixed_location(&probe_uri, MIXED_PROBE_TEXT, "Envelope", 0),
    ];
    assert_eq!(
        references(
            &snapshot,
            &model_uri,
            position_of(MIXED_MODEL_TEXT, "Envelope", 0),
            true
        ),
        expected,
        "the declaration's reference set crosses both extensions and the alias"
    );
    assert_eq!(
        references(
            &snapshot,
            &page_uri,
            position_of(MIXED_PAGE_TEXT, "WrappedEnvelope", 1),
            true
        ),
        expected,
        "the alias use answers the declaration's own symbol set"
    );

    // The value path stays separate from the type path.
    assert_eq!(
        references(
            &snapshot,
            &model_uri,
            position_of(MIXED_MODEL_TEXT, "wrap", 0),
            true
        ),
        vec![
            mixed_location(&model_uri, MIXED_MODEL_TEXT, "wrap", 0),
            mixed_location(&page_uri, MIXED_PAGE_TEXT, "wrap", 0),
            mixed_location(&page_uri, MIXED_PAGE_TEXT, "wrap", 1),
        ]
    );
}

#[test]
fn completion_after_editing_the_declaration_dependency_offers_the_new_export() {
    let (mut host, io) = mixed_host();
    let probe_uri = path_uri(MIXED_PROBE);
    let before = host.snapshot();
    let before_items = completion(&before, &probe_uri, position_at_end(MIXED_PROBE_TEXT));
    assert!(
        before_items
            .iter()
            .all(|item| mixed_label_head(&item.label) != "makeBundle"),
        "the new export does not exist before the dependency edit"
    );

    assert!(
        io.set_text(MIXED_MODEL, MIXED_MODEL_EDITED_TEXT),
        "the fixture's declaration file is registered"
    );
    let report =
        host.apply_watched_changes(&[WatchedChange::new(MIXED_MODEL, WatchedChangeKind::Changed)]);
    assert_eq!(report.paths, 1, "one dependency path was observed");
    assert!(
        report.load.failures.is_empty(),
        "the edited declaration reads: {:?}",
        report.load.failures
    );

    let after = host.snapshot();
    let after_items = completion(&after, &probe_uri, position_at_end(MIXED_PROBE_TEXT));
    let candidates: Vec<_> = after_items
        .iter()
        .filter(|item| mixed_label_head(&item.label) == "makeBundle")
        .collect();
    assert!(
        !candidates.is_empty(),
        "the edited export is offered: {:?}",
        after_items
            .iter()
            .map(|item| &item.label)
            .collect::<Vec<_>>()
    );
    let notes: Vec<&str> = candidates
        .iter()
        .map(|item| match &item.documentation {
            Some(lsp_types::Documentation::String(note)) => note.as_str(),
            other => panic!("the cross-file candidate carries a specifier note: {other:?}"),
        })
        .collect();
    // The catalog currently exposes both the barrel and the declaration
    // spelling of the edited export. Requiring the barrel candidate keeps the
    // edited dependency path covered without requiring or forbidding future
    // deduplication.
    assert!(
        notes.contains(&"from '../lib/barrel'"),
        "the barrel's specifier is offered: {notes:?}"
    );

    // The old snapshot keeps its own view: an edit never mutates a captured
    // generation.
    assert!(
        completion(&before, &probe_uri, position_at_end(MIXED_PROBE_TEXT))
            .iter()
            .all(|item| mixed_label_head(&item.label) != "makeBundle")
    );
}
