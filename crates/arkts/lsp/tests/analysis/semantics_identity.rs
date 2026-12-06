//! Contract tests for the semantic facade's identity, scope and source map
//!
//! Three kinds of evidence live here:
//!
//! * **Frozen oracles** — the migrated consumers are compared against the
//!   pre-migration answer recomputed the old way: the facade's scope against
//!   `scope::bind_parsed`, and the detached outline scope against the same
//!   direct parse + bind. The oracle is the old **output**, not a copy of the
//!   old call site: the binder is called on the same parse the snapshot serves.
//! * **Source-map round trips** — every declaration of the 149-case positive
//!   corpus must satisfy `site_of(def_at(...)) == site` and
//!   `def_at_name(site) == def_at(...)`, which is the whole claim that the
//!   facade has one cursor→definition rule and one definition→site rule.
//! * **Boundaries and failures** — shadowing, a merged `var` group, an overload
//!   group, CRLF, a non-ASCII byte before the declaration, recovered input,
//!   positions off identifiers, unbound names, sites this slice cannot path
//!   (typed signature slots and named import bindings), and a handle from an
//!   older model version.

use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::scope::{Scope, bind_parsed};
use arkts_lsp::analysis::semantics::{
    Absent, DeclarationSet, DefSite, PARTIAL_IMPORT_BINDING, PARTIAL_SIGNATURE_SLOT, Semantics,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::FileId;
use arkts_lsp::syntax::{Item, ItemKind};
use arkts_lsp::text::{Document, TextPosition, TextRange, uri_to_path};
use arkts_lsp_test_support::snapshot::{DEFAULT_URI, empty_project, snapshot_for};

const PROJECT_DIGEST: &str = "semantics-identity";

fn fixture(source: &str) -> (AnalysisSnapshot, FileId) {
    let snapshot = snapshot_for(empty_project(PROJECT_DIGEST), DEFAULT_URI, source);
    let path = uri_to_path(DEFAULT_URI).expect("the fixture URI is a path");
    let file = snapshot
        .file_id_for_path(&path)
        .expect("the fixture document is a published file");
    (snapshot, file)
}

/// The migrated positive corpus the syntax and body suites already sweep.
fn corpus_sources() -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
    arkts_lsp_test_support::legacy_corpus::load(
        &root,
        arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
    )
    .expect("migrated positive corpus")
    .into_iter()
    .map(|case| case.source)
    .collect()
}

/// Every outline item with its declaration-tree path, in source order.
fn for_each_item(items: &[Item], path: &mut Vec<u32>, visit: &mut impl FnMut(&Item, &[u32])) {
    for (index, item) in items.iter().enumerate() {
        path.push(u32::try_from(index).expect("an item index fits u32"));
        visit(item, path);
        for_each_item(&item.members, path, visit);
        path.pop();
    }
}

fn byte_offset_of(source: &str, needle: &str, occurrence: usize) -> TextPosition {
    let at = source
        .match_indices(needle)
        .nth(occurrence)
        .unwrap_or_else(|| panic!("{needle:?} occurrence {occurrence} in {source:?}"))
        .0;
    TextPosition::new(u32::try_from(at).expect("the fixture fits u32"))
}

fn site(file: FileId, range: TextRange) -> DefSite {
    DefSite {
        file,
        name_range: range,
    }
}

fn one(answer: DeclarationSet, what: &str) -> arkts_lsp::analysis::semantics::Def {
    match answer {
        DeclarationSet::One(def) => def,
        other => panic!("{what}: expected one declaration, got {other:?}"),
    }
}

/// The migrated `Semantics::scope_of` must answer what the old consumer
/// computed with `bind_parsed`: same symbols, same ranges, same errors, same
/// child scopes.
///
/// The one intended difference is the host bundle's ItemTree owner link
/// (`Scope::owner`), which `link_scopes` sets and which every lookup ignores.
/// It is normalized away here so the comparison still pins the binder's answer,
/// not the bundle's extra incrementality fact.
fn without_owner_links(scope: &mut Scope) {
    scope.owner = None;
    for child in &mut scope.child_scopes {
        without_owner_links(child);
    }
}

#[test]
fn scope_of_is_the_frozen_binder_over_the_positive_corpus() {
    let cases = corpus_sources();
    assert_eq!(cases.len(), 149, "the positive corpus shrank");
    let mut compared = 0usize;
    for source in &cases {
        let (snapshot, file) = fixture(source);
        let scope = snapshot
            .semantics()
            .scope_of(file)
            .expect("a positive case parses");
        let parsed = snapshot.parse_id(file).expect("the fixture parses");
        let mut hosted = (*scope).clone();
        let mut frozen = bind_parsed(&parsed.output);
        without_owner_links(&mut hosted);
        without_owner_links(&mut frozen);
        assert_eq!(
            hosted, frozen,
            "scope_of must be the binder's own output: {source:.160}"
        );
        compared += 1;
    }
    assert_eq!(compared, 149, "every positive case is compared");
}

/// The request facade's scope is the **host bundle's** scope, not a second
/// binder: a module load and a later scope question share one `Arc<Scope>`.
#[test]
fn a_loaded_module_and_the_facade_share_one_scope() {
    let source =
        "export const answer: number = 42;\nexport function read(): number { return answer; }\n";
    let (snapshot, file) = fixture(source);
    let graph = ModuleGraph::new(&snapshot);
    let loaded = graph.load_uri(DEFAULT_URI).expect("the fixture URI loads");
    let scope = snapshot
        .semantics()
        .scope_of(file)
        .expect("the fixture file parses");
    assert!(
        Arc::ptr_eq(&scope, &loaded.scope),
        "the facade scope must be the module load's binder bundle, not a second binder"
    );
}

/// The detached outline scope (the configuration-buffer path) must answer what
/// the old direct `syntax::parse` + `bind_parsed` pair did.
#[test]
fn the_detached_scope_is_the_frozen_direct_parse() {
    for text in [
        "{\n  \"name\": \"entry\",\n  \"version\": 1\n}",
        "{\n  // comment\n  module: { name: \"entry\" },\n}",
        "",
        "const ignored = 'json5';\n",
    ] {
        assert_eq!(
            *Semantics::detached_scope(text),
            bind_parsed(&arkts_lsp::syntax::parse(text)),
            "the detached path is the historical direct parse for {text:?}"
        );
    }
}

/// Every declaration name token of every positive case must round-trip: the
/// cursor rule finds it, the source-map rule returns the same site, and the
/// reverse rule rebuilds the same handle.
#[test]
fn every_positive_corpus_declaration_round_trips_through_the_source_map() {
    let cases = corpus_sources();
    let mut sites = 0usize;
    for source in &cases {
        let (snapshot, file) = fixture(source);
        let semantics = snapshot.semantics();
        let parsed = snapshot.parse_id(file).expect("the fixture parses");
        let mut path = Vec::new();
        for_each_item(
            &parsed.output.module.items,
            &mut path,
            &mut |item, _path| {
                let Some(name_range) = item.name_range.filter(|range| !range.is_empty()) else {
                    return;
                };
                let declaration = site(file, name_range);
                let def = one(
                    semantics.def_at(file, name_range.start()),
                    &format!("declaration {name_range:?} of {source:.120}"),
                );
                assert_eq!(
                    def.site(),
                    declaration,
                    "the cursor names the declaration's own token: {source:.120}"
                );
                assert_eq!(semantics.site_of(&def), Some(declaration));
                assert_eq!(
                    semantics.def_at_name(declaration),
                    Some(def.clone()),
                    "the reverse rule rebuilds the handle: {source:.120}"
                );
                assert_eq!(def.kind(), item.kind);
                sites += 1;
            },
        );
    }
    assert_eq!(
        sites, 398,
        "the measured declaration-site count over the 149 cases"
    );
}

/// A same-named declaration in an inner block shadows the outer one: the use
/// resolves to the nearest declaration, never to the merged name.
#[test]
fn a_shadowed_use_resolves_to_the_innermost_declaration() {
    let source = concat!(
        "const x = 1;\n",
        "function f() {\n",
        "  const x = 2;\n",
        "  return x;\n",
        "}\n",
    );
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let inner = source.find("const x = 2;").expect("inner declaration") + "const ".len();
    let use_at = source.rfind("x;").expect("inner use");
    let def = one(
        semantics.def_at(file, TextPosition::new(use_at as u32)),
        "a shadowed use",
    );
    assert_eq!(
        def.site().name_range,
        TextRange::new((inner as u32).into(), (inner as u32 + 1).into()),
        "the inner `x` is the answer"
    );
}

/// A merged `var` group answers `Merged` with every declaration in source
/// order, and each member keeps its own site.
#[test]
fn a_merged_var_group_answers_each_declaration() {
    let source = "var m2 = 1;\nvar m2 = 2;\nlet r2 = m2;\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let use_at = source.rfind("m2").expect("the use") as u32;
    let DeclarationSet::Merged(defs) = semantics.def_at(file, TextPosition::new(use_at)) else {
        panic!("a merged var group must answer Merged");
    };
    assert_eq!(defs.len(), 2);
    let first = byte_offset_of(source, "m2", 0);
    let second = byte_offset_of(source, "m2", 1);
    assert_eq!(
        defs.iter()
            .map(|def| def.site().name_range.start())
            .collect::<Vec<_>>(),
        vec![first, second],
        "the group is in source order"
    );
    for def in defs.iter() {
        let declaration = def.site();
        assert_eq!(semantics.site_of(def), Some(declaration));
        assert_eq!(semantics.def_at_name(declaration), Some(def.clone()));
    }
}

/// A bodyless overload signature plus its implementation is one declaration
/// group: `Merged` with one handle per member.
#[test]
fn an_overload_group_answers_each_signature() {
    let source = concat!(
        "function f(a: number): number;\n",
        "function f(a: string): string;\n",
        "function f(a: any): any { return a; }\n",
        "f(1);\n",
    );
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let use_at = source.rfind("f(1)").expect("the use") as u32;
    let DeclarationSet::Merged(defs) = semantics.def_at(file, TextPosition::new(use_at)) else {
        panic!("an overload group must answer Merged");
    };
    assert_eq!(defs.len(), 3);
    for def in defs.iter() {
        assert_eq!(def.kind(), ItemKind::Function);
    }
}

/// CRLF and a non-ASCII byte before the declaration change byte offsets but
/// not the answer: the ranges are the parser's ranges into the same text.
#[test]
fn crlf_and_non_ascii_text_keep_the_source_map_exact() {
    let source = "const smile = \"😀\";\r\nconst next = 1;\r\nlet used = next;\r\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let declaration_at = byte_offset_of(source, "next", 0);
    let use_at = byte_offset_of(source, "next", 1);
    let declaration = site(
        file,
        TextRange::new(declaration_at, declaration_at + TextPosition::new(4)),
    );
    let def = one(semantics.def_at(file, declaration_at), "the declaration");
    assert_eq!(def.site(), declaration);
    let used = one(semantics.def_at(file, use_at), "the use");
    assert_eq!(used.site(), declaration);
    assert_eq!(semantics.def_at_name(declaration), Some(def));
}

/// Recovered (incomplete) input still answers for the declarations it did
/// record, and never panics.
#[test]
fn recovered_input_answers_for_the_declarations_it_records() {
    let source = "function f( {\n  const x = 1;\n  x\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let parsed = snapshot
        .parse_id(file)
        .expect("recovered input still parses");
    let mut path = Vec::new();
    let mut saw_declaration = false;
    for_each_item(
        &parsed.output.module.items,
        &mut path,
        &mut |item, _path| {
            let Some(name_range) = item.name_range.filter(|range| !range.is_empty()) else {
                return;
            };
            saw_declaration = true;
            let def = one(
                semantics.def_at(file, name_range.start()),
                "a recovered declaration",
            );
            assert_eq!(def.site().name_range, name_range);
        },
    );
    assert!(saw_declaration, "the recovered outline holds a declaration");
    let whitespace = byte_offset_of(source, " ", 0);
    assert_eq!(
        semantics.def_at(file, whitespace),
        DeclarationSet::Absent(Absent::NotAnIdentifier)
    );
}

/// A name nothing binds has no declaration, and the answer says so.
#[test]
fn an_unbound_use_answers_no_binding() {
    let source = "const a = missingName;\n";
    let (snapshot, file) = fixture(source);
    let at = byte_offset_of(source, "missingName", 0);
    assert_eq!(
        snapshot.semantics().def_at(file, at),
        DeclarationSet::Absent(Absent::NoBinding)
    );
}

/// A typed signature slot is a binder declaration the outline declaration tree
/// does not hold: the answer names the boundary instead of inventing a path.
#[test]
fn a_parameter_site_answers_the_signature_slot_boundary() {
    let source = "function f(alpha: number) { return alpha; }\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    for occurrence in [0, 1] {
        let at = byte_offset_of(source, "alpha", occurrence);
        assert_eq!(
            semantics.def_at(file, at),
            DeclarationSet::Absent(Absent::Partial(PARTIAL_SIGNATURE_SLOT)),
            "occurrence {occurrence}"
        );
    }
}

/// A default import binds its token in the clause the outline records; a named
/// import binding is a binder fact with no outline declaration, and the answer
/// names that boundary.
#[test]
fn import_bindings_answer_what_this_slice_can_path() {
    let source = "import X from \"./m\";\nimport { a } from \"./m\";\nlet b = X;\nlet c = a;\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let x_use = byte_offset_of(source, "X", 1);
    let def = one(semantics.def_at(file, x_use), "a default-import use");
    assert_eq!(def.kind(), ItemKind::Import);
    assert_eq!(semantics.def_at_name(def.site()), Some(def));

    let named_use = byte_offset_of(source, "a", 1);
    assert_eq!(
        semantics.def_at(file, named_use),
        DeclarationSet::Absent(Absent::Partial(PARTIAL_IMPORT_BINDING))
    );
    let named_declaration = byte_offset_of(source, "a", 0);
    assert_eq!(
        semantics.def_at(file, named_declaration),
        DeclarationSet::Absent(Absent::Partial(PARTIAL_IMPORT_BINDING))
    );
}

/// A handle minted under one model version is stale under the next: the gate
/// refuses the old range instead of serving text it no longer describes.
#[test]
fn a_handle_from_another_model_version_is_stale() {
    let mut host = AnalysisHost::new(
        empty_project(PROJECT_DIGEST),
        Arc::new(arkts_lsp::resolution::sdk::SdkModel::empty()),
    );
    host.open(Document::new(DEFAULT_URI, 1, "const a = 1;\n"));
    let first = host.snapshot();
    let path = uri_to_path(DEFAULT_URI).expect("the fixture URI is a path");
    let file = first.file_id_for_path(&path).expect("the file id");
    let first_semantics = first.semantics();
    let def = one(
        first_semantics.def_at(file, byte_offset_of("const a = 1;\n", "a", 0)),
        "the first generation",
    );
    assert_eq!(first_semantics.site_of(&def), Some(def.site()));

    host.open(Document::new(
        DEFAULT_URI,
        2,
        "const a = 1;\nconst b = 2;\n",
    ));
    let second = host.snapshot();
    let second_semantics = second.semantics();
    assert_ne!(
        first_semantics.version(),
        second_semantics.version(),
        "an edit moves the model version"
    );
    assert_eq!(second_semantics.site_of(&def), None);
    assert_eq!(
        second_semantics.revalidate(&def),
        DeclarationSet::Absent(Absent::Stale)
    );
    // The same version answers its own handle, so the gate is version
    // equality rather than a blanket refusal.
    assert_eq!(
        first_semantics.revalidate(&def),
        DeclarationSet::One(def.clone())
    );
}

/// The model version is a value of the four axes: two snapshots of one
/// generation are equal, and a later generation differs.
#[test]
fn the_model_version_is_stable_within_one_generation() {
    let (snapshot, file) = fixture("const a = 1;\n");
    let version = snapshot.model_version();
    assert_eq!(version, snapshot.model_version());
    assert_eq!(version, snapshot.semantics().version());
    assert_eq!(version.snapshot, snapshot.revision);
    assert_eq!(
        version.inputs,
        snapshot.model_version().inputs,
        "the input digest is a function of the frozen completeness"
    );
    // The axis set is closed: an empty project snapshot has not attempted a
    // load, so the projection is `NotAttempted`, not a fabricated `Ready`.
    assert_eq!(
        version.load,
        arkts_lsp::analysis::version::LoadState::NotAttempted
    );
    assert_eq!(
        snapshot.model_version().structural,
        snapshot.structural_epoch()
    );
    assert!(snapshot.semantics().scope_of(file).is_some());
}
