//! Contract tests for the semantic facade's member, signature and type answers
//! ( slices S2/S3).
//!
//! Three kinds of evidence live here:
//!
//! * **The member face is the declaration's own members** — `members_of` is
//!   checked against the outline declaration tree for local bodies (a frozen
//!   oracle computed the old way, from the parser's own items), and against the
//!   inherited base declarations for cross-file and SDK shapes.
//! * **One cursor rule** — every member the facade answers for must satisfy the
//!   facade's existing cursor contract: `def_at` on the member's own name token
//!   answers exactly the declaration that member's `DefSite` names, in the same
//!   file, with no second name search.
//! * **Boundaries and failures** — empty and recovered declarations, duplicate
//!   properties, overload groups, an unresolved base (absence becomes
//!   unprovable), CRLF and non-ASCII text, handles from an older generation,
//!   and a handle that must not keep the parse alive.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::sdk_surface::{Degradation, ModuleCache};
use arkts_lsp::analysis::semantics::{
    Absent, DeclarationSet, Def, DefSite, Member, MemberLookup, MemberOwner, MemberSet, MemberType,
    Members, PARTIAL_MEMBER_SURFACE, Semantics, Signatures,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{FileId, MemLoaderIo};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{ItemKind, lex};
use arkts_lsp::text::{Document, TextPosition, TextRange, path_to_uri, uri_to_path};
use arkts_lsp_test_support::sdk_fixture::{PAGE_REL, SdkFixture};
use arkts_lsp_test_support::snapshot::{
    DEFAULT_URI, empty_project, host_with, single_module_project, snapshot_for,
};

const PROJECT_DIGEST: &str = "semantics-members";

// --------------------------------------------------------------- fixtures

fn fixture(source: &str) -> (AnalysisSnapshot, FileId) {
    let snapshot = snapshot_for(empty_project(PROJECT_DIGEST), DEFAULT_URI, source);
    let path = uri_to_path(DEFAULT_URI).expect("the fixture URI is a path");
    let file = snapshot
        .file_id_for_path(&path)
        .expect("the fixture document is a published file");
    (snapshot, file)
}

/// The byte range of the `occurrence`-th whole-word `needle` in `text`.
fn word_range(text: &str, needle: &str, occurrence: usize) -> TextRange {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = text.as_bytes();
    let mut search = 0usize;
    let mut found = None;
    for _ in 0..=occurrence {
        let at = loop {
            let at = text[search..]
                .find(needle)
                .unwrap_or_else(|| panic!("needle {needle:?} #{occurrence} in {text:?}"))
                + search;
            let before = at.checked_sub(1).map(|index| bytes[index]);
            let after = bytes.get(at + needle.len()).copied();
            if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
                break at;
            }
            search = at + needle.len();
        };
        found = Some(at);
        search = at + needle.len();
    }
    let at = found.expect("the loop runs at least once");
    TextRange::new(
        TextPosition::new(u32::try_from(at).expect("the fixture fits u32")),
        TextPosition::new(u32::try_from(at + needle.len()).expect("the fixture fits u32")),
    )
}

fn at(text: &str, needle: &str, occurrence: usize) -> TextPosition {
    word_range(text, needle, occurrence).start()
}

fn one(answer: DeclarationSet, what: &str) -> Def {
    match answer {
        DeclarationSet::One(def) => def,
        other => panic!("{what}: expected one declaration, got {other:?}"),
    }
}

fn declared_at(
    semantics: &Semantics<'_, '_>,
    file: FileId,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> Def {
    one(semantics.def_at(file, at(text, needle, occurrence)), needle)
}

fn member_set(answer: Members, what: &str) -> MemberSet {
    match answer {
        Members::Set(set) => set,
        Members::Absent(reason) => panic!("{what}: expected a member set, got {reason:?}"),
    }
}

fn member_named<'s>(set: &'s MemberSet, name: &str) -> &'s Member {
    match set.lookup(name) {
        MemberLookup::One(member) => member,
        other => panic!("expected one member {name:?}, got {other:?}"),
    }
}

fn names(set: &MemberSet) -> Vec<&str> {
    set.members().iter().map(Member::name).collect()
}

/// The declaration a member's site names, through the facade's cursor rule.
fn alias_def(semantics: &Semantics<'_, '_>, member: &Member) -> Def {
    one(
        semantics.def_at(member.site().file, member.site().name_range.start()),
        member.name(),
    )
}

/// Two facade sessions that share a `ModuleCache` read one declaration parse;
/// two `with_graph` sessions (a fresh memo each) ask the parse entry again.
#[test]
fn a_shared_module_cache_serves_two_facade_sessions_once() {
    let source = "class Box {\n  run(x: number): void {}\n}\nconst b = new Box();\nb.\n";
    let (snapshot, file) = fixture(source);
    let graph = ModuleGraph::new(&snapshot);
    let cache = ModuleCache::default();
    let token = at(source, "Box", 0);

    let first = Semantics::with_graph_and_cache(&snapshot, &graph, cache.clone());
    let def = one(first.def_at(file, token), "Box");
    let _ = first.members_of(&def);
    let before = snapshot.query_stat(QueryKind::Parse);
    let second = Semantics::with_graph_and_cache(&snapshot, &graph, cache);
    let _ = second.members_of(&def);
    let after = snapshot.query_stat(QueryKind::Parse);
    assert_eq!(
        (after.executions, after.hits),
        (before.executions, before.hits),
        "the shared ModuleCache serves the second surface without a parse ask"
    );

    // Negative control: one memo per session asks the parse entry again.
    let a = Semantics::with_graph(&snapshot, &graph);
    let _ = a.members_of(&def);
    let mid = snapshot.query_stat(QueryKind::Parse);
    let b = Semantics::with_graph(&snapshot, &graph);
    let _ = b.members_of(&def);
    let end = snapshot.query_stat(QueryKind::Parse);
    assert!(
        (end.executions, end.hits) != (mid.executions, mid.hits),
        "a fresh ModuleCache asks the parse entry again: the shared memo is load-bearing"
    );
}

/// The `MemberOwner` shapes stay distinguishable: one declaration, a merged
/// ambient group with its sites, a projected expression, and a whole module.
#[test]
fn member_owner_distinguishes_declaration_group_expression_and_module() {
    // A single declaration: the owner is its site, and the name query's member
    // handles are the same values `members_of` answers for that site.
    let source = "class Box {\n  run(x: number): void {}\n}\nconst b = new Box();\nb.\n";
    let (snapshot, file) = fixture(source);
    let graph = ModuleGraph::new(&snapshot);
    let main = graph.load_uri(DEFAULT_URI).expect("the fixture URI loads");
    let semantics = Semantics::with_graph(&snapshot, &graph);
    let box_def = declared_at(&semantics, file, source, "Box", 0);
    let named = member_set(semantics.members_of_name(&main, "Box"), "Box");
    assert_eq!(
        named.owner(),
        &MemberOwner::Declaration(box_def.site()),
        "a single declaration keeps its site"
    );
    let by_site = member_set(semantics.members_of(&box_def), "Box");
    assert_eq!(
        named.members(),
        by_site.members(),
        "the name query answers the same member handles as the site query"
    );

    // A projected expression.
    let tokens = lex(source).tokens;
    let receiver_end = tokens
        .iter()
        .rposition(|token| &source[token.range] == "b")
        .expect("the fixture ends with the receiver b");
    let expression = member_set(
        semantics.members_of_expression(&main, source, &tokens, receiver_end),
        "the b receiver",
    );
    assert_eq!(
        expression.owner(),
        &MemberOwner::Expression,
        "a projected expression is its own owner shape"
    );

    // A whole module.
    let module = member_set(semantics.module_members(file), "the fixture module");
    assert_eq!(module.owner(), &MemberOwner::Module);
}

/// A merged ambient group carries every declaration site it resolved.
#[test]
fn a_member_group_owner_lists_every_declaration_site() {
    const PAGE: &str = "pick(1);\n";
    const A_DTS: &str = "declare function pick(value: number): number;\n";
    const B_DTS: &str = "declare const pick: number;\n";
    let fixture = SdkFixture::new()
        .sdk_file("openharmony/ets/api/global/a.d.ts", A_DTS)
        .sdk_file("openharmony/ets/api/global/b.d.ts", B_DTS)
        .project_file(PAGE_REL, PAGE);
    let io: Arc<MemLoaderIo> = fixture.mem_io();
    let source_root = fixture.project_path("entry/src/main/ets");
    let project = single_module_project(
        fixture.project_root(),
        &source_root,
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "member-owner-group",
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        fixture.sdk_root().to_path_buf(),
    ));
    let path = fixture.project_path(PAGE_REL);
    let uri = path_to_uri(&path);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.open(Document::from_path(uri.clone(), &path, 1, PAGE));
    let load = host.preload_project();
    assert!(load.report.failures.is_empty(), "the fixture preloads");
    let a_path = fixture.sdk_path("openharmony/ets/api/global/a.d.ts");
    let b_path = fixture.sdk_path("openharmony/ets/api/global/b.d.ts");
    host.load_reachable(&[a_path, b_path]);
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let main = graph.load_uri(&uri).expect("the page loads");
    assert!(
        !graph.resolve_ambient_group("pick").is_empty(),
        "the fixture publishes the ambient group: {:?}",
        graph.resolve_ambient_group("pick")
    );
    let set = member_set(
        snapshot.semantics().members_of_name(&main, "pick"),
        "the ambient group",
    );
    let MemberOwner::Group(sites) = set.owner() else {
        panic!("an ambient group has a group owner: {:?}", set.owner());
    };
    assert_eq!(sites.len(), 2, "both declarations are listed: {sites:?}");
    assert!(
        sites.iter().all(|site| site.file
            == snapshot
                .file_id_for_path(&fixture.sdk_path("openharmony/ets/api/global/a.d.ts"))
                .unwrap_or(site.file)
            || site.file
                == snapshot
                    .file_id_for_path(&fixture.sdk_path("openharmony/ets/api/global/b.d.ts"))
                    .unwrap_or(site.file)),
        "the sites belong to the two SDK files: {sites:?}"
    );
}

// ------------------------------------------------------- local declarations

/// A struct's `fields()`/`methods()` are its declared members, and every
/// answered member is the declaration the facade's one cursor rule names.
#[test]
fn a_struct_answers_its_fields_and_methods_from_the_declaration_surface() {
    let source =
        "struct Point {\n  x: number;\n  y: number;\n  move(dx: number, dy: number): void {}\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let point = declared_at(&semantics, file, source, "Point", 0);
    let set = member_set(semantics.members_of(&point), "Point");

    assert_eq!(set.owner(), &MemberOwner::Declaration(point.site()));
    assert_eq!(names(&set), ["x", "y", "move"]);
    let fields: Vec<&str> = set.fields().map(Member::name).collect();
    assert_eq!(fields, ["x", "y"]);
    let methods: Vec<&str> = set.methods().map(Member::name).collect();
    assert_eq!(methods, ["move"]);
    assert_eq!(member_named(&set, "x").kind(), ItemKind::Field);
    assert_eq!(member_named(&set, "move").kind(), ItemKind::Function);
    assert!(set.complete());
    assert!(set.degraded().is_empty());

    // The cursor rule is shared: a member's own name token answers the same
    // declaration `members_of` reported, not a same-named sibling.
    for member in set.members() {
        assert_eq!(
            member.site(),
            DefSite {
                file,
                name_range: word_range(source, member.name(), 0)
            },
            "the member's site is its own name token"
        );
        let cursor = one(
            semantics.def_at(file, member.site().name_range.start()),
            member.name(),
        );
        assert_eq!(cursor.site(), member.site());
    }
}

/// The member face and the outline declaration tree agree on a plain body: the
/// frozen oracle is the parser's own item list, not the surface recomputed.
#[test]
fn the_member_face_agrees_with_the_outline_declaration_tree() {
    let source = "interface Shape {\n  width: number;\n  height: number;\n  area(): number;\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let shape = declared_at(&semantics, file, source, "Shape", 0);
    let set = member_set(semantics.members_of(&shape), "Shape");

    let parsed = snapshot.parse_id(file).expect("the fixture parses");
    let item = parsed
        .output
        .module
        .items
        .iter()
        .find(|item| item.name_range == Some(shape.site().name_range))
        .expect("the outline holds the declaration");
    let outline: Vec<(&str, ItemKind)> = item
        .members
        .iter()
        .map(|member| (member.name.as_deref().expect("a named member"), member.kind))
        .collect();
    let answered: Vec<(&str, ItemKind)> = set
        .members()
        .iter()
        .map(|member| (member.name(), member.kind()))
        .collect();
    assert_eq!(answered, outline);
}

/// A declaration nested in a namespace is reachable by its own site, and its
/// members are the nested declaration's members.
#[test]
fn a_nested_declaration_answers_its_own_members() {
    let source = "namespace outer {\n  interface Inner {\n    value: number;\n  }\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let outer = declared_at(&semantics, file, source, "outer", 0);
    let outer_members = member_set(semantics.members_of(&outer), "outer");
    assert_eq!(names(&outer_members), ["Inner"]);
    assert_eq!(
        member_named(&outer_members, "Inner").kind(),
        ItemKind::Interface
    );

    let inner = declared_at(&semantics, file, source, "Inner", 0);
    let inner_members = member_set(semantics.members_of(&inner), "Inner");
    assert_eq!(names(&inner_members), ["value"]);
    assert_eq!(
        member_named(&inner_members, "value").kind(),
        ItemKind::Field
    );
}

/// A namespace `export { Local as Alias }` row publishes the **target**
/// declaration under the alias: the member's kind is the local declaration's,
/// its site is the local declaration's own name token, and the cursor rule
/// answers that declaration.
#[test]
fn a_namespace_alias_export_keeps_the_target_declarations_identity() {
    let source =
        "class Local {\n  value: number;\n}\nnamespace N {\n  export { Local as Alias };\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let namespace = declared_at(&semantics, file, source, "N", 0);
    let set = member_set(semantics.members_of(&namespace), "N");
    assert_eq!(names(&set), ["Alias"]);
    let alias = member_named(&set, "Alias");
    assert_eq!(alias.kind(), ItemKind::Class, "the alias names the class");
    assert_eq!(
        alias.site(),
        DefSite {
            file,
            name_range: word_range(source, "Local", 0),
        },
        "the member keeps the local declaration's own name token"
    );
    let cursor = one(
        semantics.def_at(file, alias.site().name_range.start()),
        "Alias",
    );
    assert_eq!(cursor.site(), alias.site());
    // The target declaration answers its own members through the same face.
    let local = one(
        semantics.def_at(file, alias.site().name_range.start()),
        "Local",
    );
    let local_set = member_set(semantics.members_of(&local), "Local");
    assert_eq!(names(&local_set), ["value"]);
}

/// A namespace export row whose local name names nothing has no declaration
/// identity: the facade does not publish it as a member, and absence in the
/// incomplete set is a reason rather than `NoBinding`.
#[test]
fn an_unresolved_namespace_export_row_is_not_published_as_a_member() {
    let source = "namespace N {\n  export { Missing as Alias };\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let namespace = declared_at(&semantics, file, source, "N", 0);
    let set = member_set(semantics.members_of(&namespace), "N");
    assert!(
        set.members().is_empty(),
        "no member without a declaration site"
    );
    assert!(!set.complete());
    assert_eq!(
        set.lookup("Alias"),
        MemberLookup::Absent(Absent::Partial(PARTIAL_MEMBER_SURFACE))
    );
}

/// A nested namespace `export { Local as Alias }` resolves the **nearest
/// enclosing** declaration: the row inside `B.Inner` sees `B.Local`, never a
/// same-named `A.Local` the module-wide pre-order walk would reach first.
#[test]
fn a_nested_namespace_export_resolves_the_nearest_enclosing_declaration() {
    let source = "namespace A {\n  export class Local {\n    a: number;\n  }\n}\nnamespace B {\n  export class Local {\n    b: number;\n  }\n  export namespace Inner {\n    export { Local as Alias };\n  }\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let inner = declared_at(&semantics, file, source, "Inner", 0);
    let set = member_set(semantics.members_of(&inner), "Inner");
    assert_eq!(names(&set), ["Alias"]);
    let alias = member_named(&set, "Alias");
    assert_eq!(
        alias.site(),
        DefSite {
            file,
            name_range: word_range(source, "Local", 1),
        },
        "the alias binds B.Local, not A.Local"
    );
    assert_eq!(alias.kind(), ItemKind::Class);
    assert!(set.complete());
    let cursor = one(
        semantics.def_at(file, alias.site().name_range.start()),
        "Alias",
    );
    assert_eq!(cursor.site(), alias.site());
    let target = member_set(semantics.members_of(&cursor), "B.Local");
    assert_eq!(names(&target), ["b"], "B.Local's own members");
}

/// The enclosing namespace shadows the module top level: a `Local` declared in
/// the row's own namespace wins over a same-named module-level declaration.
#[test]
fn an_enclosing_namespace_shadows_the_module_top_level() {
    let source = "class Local {\n  top: number;\n}\nnamespace N {\n  export class Local {\n    inner: number;\n  }\n  export namespace Inner {\n    export { Local as Alias };\n  }\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let inner = declared_at(&semantics, file, source, "Inner", 0);
    let set = member_set(semantics.members_of(&inner), "Inner");
    let alias = member_named(&set, "Alias");
    assert_eq!(
        alias.site(),
        DefSite {
            file,
            name_range: word_range(source, "Local", 1),
        },
        "the alias binds the namespace-local Local"
    );
    let target = member_set(semantics.members_of(&alias_def(&semantics, alias)), "Local");
    assert_eq!(names(&target), ["inner"]);
}

/// The module-scope fallback is the module's **top level** only: a same-named
/// declaration inside an unrelated namespace must not be reached, so the row
/// stays unresolved (fail-closed) instead of binding `A.Local`.
#[test]
fn a_module_scope_fallback_does_not_reach_an_unrelated_namespace() {
    let source = "namespace A {\n  export class Local {\n    a: number;\n  }\n}\nnamespace B {\n  export namespace Inner {\n    export { Local as Alias };\n  }\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let inner = declared_at(&semantics, file, source, "Inner", 0);
    let set = member_set(semantics.members_of(&inner), "Inner");
    assert!(
        set.members().is_empty(),
        "an unrelated namespace's Local is not a module-scope binding"
    );
    assert!(!set.complete());
}

/// The scope chain is exhaustive: a local name nothing in the chain declares
/// stays fail-closed instead of binding an unrelated nested declaration.
#[test]
fn an_unresolved_nested_namespace_export_row_stays_unpublished() {
    let source =
        "namespace Outer {\n  export namespace Inner {\n    export { Missing as Alias };\n  }\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let inner = declared_at(&semantics, file, source, "Inner", 0);
    let set = member_set(semantics.members_of(&inner), "Inner");
    assert!(set.members().is_empty());
    assert!(!set.complete());
}

/// An overloaded method is one member carrying every declared signature; a
/// duplicated property is the surface's one member beside the checker's
/// duplicate diagnostic — the facade does not create a second duplicate model.
#[test]
fn overloads_keep_every_signature_and_duplicates_stay_one_member() {
    let source = "interface Grouped {\n  run(x: number): string;\n  run(x: string): number;\n  x: number;\n  x: string;\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let grouped = declared_at(&semantics, file, source, "Grouped", 0);
    let set = member_set(semantics.members_of(&grouped), "Grouped");

    let names = names(&set);
    assert_eq!(names.iter().filter(|name| **name == "run").count(), 1);
    assert_eq!(names.iter().filter(|name| **name == "x").count(), 1);

    let run = member_named(&set, "run");
    match semantics.signature_of(run) {
        Signatures::Set(signatures) => {
            let labels: Vec<&str> = signatures
                .signatures()
                .iter()
                .map(|signature| signature.label())
                .collect();
            assert_eq!(labels, ["run(x: number): string", "run(x: string): number"]);
            assert_eq!(
                signatures.signatures()[0].declaration_label(),
                "run(x: number)"
            );
            assert_eq!(signatures.signatures()[0].parameters().len(), 1);
            assert_eq!(
                signatures.signatures()[0].parameters()[0].label(),
                "x: number"
            );
            assert_eq!(signatures.signatures()[0].return_type(), Some("string"));
            assert_eq!(signatures.signatures()[1].return_type(), Some("number"));
            assert!(signatures.complete());
        }
        other => panic!("run is callable: {other:?}"),
    }
    // `x` is a property, not a callable: the answer is an explicit failure to
    // prove a signature, never a fabricated empty one.
    match semantics.signature_of(member_named(&set, "x")) {
        Signatures::Absent(Absent::UnknownType) => {}
        other => panic!("a property has no provable call signature: {other:?}"),
    }
}

/// A member's declared type is the surface's reading of its own annotation;
/// an unannotated member is an explicit unknown, never a guessed type.
#[test]
fn a_member_type_is_read_from_its_declaration_or_explicitly_unknown() {
    let typed = "interface Typed {\n  value: number;\n  label: string;\n}\n";
    let (snapshot, file) = fixture(typed);
    let semantics = snapshot.semantics();
    let declaration = declared_at(&semantics, file, typed, "Typed", 0);
    let set = member_set(semantics.members_of(&declaration), "Typed");
    match semantics.type_of(member_named(&set, "value")) {
        MemberType::Known { display, .. } => assert_eq!(display, "number"),
        other => panic!("value is annotated: {other:?}"),
    }
    match semantics.type_of(member_named(&set, "label")) {
        MemberType::Known { display, .. } => assert_eq!(display, "string"),
        other => panic!("label is annotated: {other:?}"),
    }

    let untyped = "interface Untyped {\n  value;\n}\n";
    let (snapshot, file) = fixture(untyped);
    let semantics = snapshot.semantics();
    let declaration = declared_at(&semantics, file, untyped, "Untyped", 0);
    let set = member_set(semantics.members_of(&declaration), "Untyped");
    assert_eq!(
        semantics.type_of(member_named(&set, "value")),
        MemberType::Unknown(Absent::UnknownType)
    );
}

// -------------------------------------------------------- cross-file + SDK

struct ProjectFixture {
    host: AnalysisHost,
}

impl ProjectFixture {
    fn new(files: &[(&Path, &str)], open: &Path, source: &str) -> ProjectFixture {
        let io = Arc::new(MemLoaderIo::new());
        for (path, text) in files {
            io.add_file(path, (*text).to_string());
        }
        let mut host = host_with(project(), io);
        host.open(Document::from_path(path_to_uri(open), open, 1, source));
        host.preload_project();
        ProjectFixture { host }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

const ROOT: &str = "/semantics-members/project";
const ETS_ROOT: &str = "/semantics-members/project/entry/src/main/ets";
const BASE: &str = "/semantics-members/project/entry/src/main/ets/pages/base.ets";
const PAGE: &str = "/semantics-members/project/entry/src/main/ets/pages/Index.ets";
const BASE_SOURCE: &str =
    "export class Base {\n  baseField: number = 1;\n  baseMethod(value: number): void {}\n}\n";
const PAGE_SOURCE: &str =
    "import { Base } from './base';\nexport class Sub extends Base {\n  own: string = '';\n}\n";

fn project() -> Arc<arkts_lsp::project::model::ProjectModel> {
    single_module_project(
        Path::new(ROOT),
        Path::new(ETS_ROOT),
        &[],
        SdkVersions::default(),
        PROJECT_DIGEST,
    )
}

/// An imported base class contributes its declared members to the subclass, and
/// each inherited member keeps the base file's own declaration site.
#[test]
fn an_imported_base_contributes_members_with_their_own_sites() {
    let fixture = ProjectFixture::new(
        &[
            (Path::new(BASE), BASE_SOURCE),
            (Path::new(PAGE), PAGE_SOURCE),
        ],
        Path::new(PAGE),
        PAGE_SOURCE,
    );
    let snapshot = fixture.snapshot();
    let semantics = snapshot.semantics();
    let base_file = snapshot
        .file_id_for_path(Path::new(BASE))
        .expect("the base module is published");
    let page_file = snapshot
        .file_id_for_path(Path::new(PAGE))
        .expect("the open page is published");

    let sub = declared_at(&semantics, page_file, PAGE_SOURCE, "Sub", 0);
    let set = member_set(semantics.members_of(&sub), "Sub");
    assert_eq!(names(&set), ["own", "baseField", "baseMethod"]);
    assert!(!member_named(&set, "own").inherited());
    for inherited in ["baseField", "baseMethod"] {
        let member = member_named(&set, inherited);
        assert!(member.inherited(), "{inherited} is inherited");
        assert_eq!(member.site().file, base_file);
        assert_eq!(
            member.site().name_range,
            word_range(BASE_SOURCE, inherited, 0),
            "{inherited} keeps its base declaration's token"
        );
        // The cursor rule agrees in the base file too.
        let cursor = one(
            semantics.def_at(base_file, member.site().name_range.start()),
            inherited,
        );
        assert_eq!(cursor.site(), member.site());
    }

    // The base declaration answers the same members as its own, not inherited.
    let base = declared_at(&semantics, base_file, BASE_SOURCE, "Base", 0);
    let base_set = member_set(semantics.members_of(&base), "Base");
    assert_eq!(names(&base_set), ["baseField", "baseMethod"]);
    assert!(base_set.members().iter().all(|member| !member.inherited()));
    for member in base_set.members() {
        assert_eq!(member.site(), member_named(&set, member.name()).site());
    }

    // The subclass members are also callable/typed through the same facade.
    match semantics.signature_of(member_named(&set, "baseMethod")) {
        Signatures::Set(signatures) => {
            assert_eq!(
                signatures.signatures()[0].label(),
                "baseMethod(value: number): void"
            );
        }
        other => panic!("baseMethod is callable: {other:?}"),
    }
}

const DEMO_DTS: &str = "declare class SdkBase {\n  sdkField: number;\n  sdkMethod(value: number): void;\n}\nexport { SdkBase };\n";
const SDK_PAGE: &str = "import { SdkBase } from '@ohos.demo';\nexport class Page extends SdkBase {\n  pageField: number = 0;\n}\n";

struct SdkProjectFixture {
    host: AnalysisHost,
    page_path: PathBuf,
    sdk_path: PathBuf,
}

impl SdkProjectFixture {
    fn new() -> SdkProjectFixture {
        let fixture = SdkFixture::new()
            .declaration("@ohos.demo", DEMO_DTS)
            .project_file(PAGE_REL, SDK_PAGE);
        let io = fixture.mem_io();
        let project = single_module_project(
            fixture.project_root(),
            &fixture.project_path("entry/src/main/ets"),
            &[],
            SdkVersions {
                compile: Some("5.0.0(12)".to_string()),
                compatible: None,
                target: None,
            },
            PROJECT_DIGEST,
        );
        let sdk = Arc::new(SdkModel::load(
            io.as_ref(),
            fixture.sdk_root().to_path_buf(),
        ));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io);
        let load = host.preload_project();
        assert!(
            load.report.failures.is_empty(),
            "the fixture preload reports no failure: {:?}",
            load.report.failures
        );
        let page = fixture.project_path(PAGE_REL);
        host.open_document(Document::from_path(path_to_uri(&page), &page, 1, SDK_PAGE));
        SdkProjectFixture {
            host,
            page_path: page,
            sdk_path: fixture.sdk_path("openharmony/ets/api/@ohos.demo.d.ts"),
        }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// An SDK declaration reached from a project class goes through the same member
/// face as a project declaration: the inherited members carry the SDK file's
/// site, and the SDK declaration answers the same members as its own.
#[test]
fn an_sdk_base_contributes_members_through_the_same_face() {
    let fixture = SdkProjectFixture::new();
    let snapshot = fixture.snapshot();
    let semantics = snapshot.semantics();
    let sdk_file = snapshot
        .file_id_for_path(&fixture.sdk_path)
        .expect("the SDK declaration is published");
    let page = snapshot
        .file_id_for_path(&fixture.page_path)
        .expect("the SDK fixture page is published");

    let page_decl = declared_at(&semantics, page, SDK_PAGE, "Page", 0);
    let set = member_set(semantics.members_of(&page_decl), "Page");
    assert_eq!(names(&set), ["pageField", "sdkField", "sdkMethod"]);
    for inherited in ["sdkField", "sdkMethod"] {
        let member = member_named(&set, inherited);
        assert!(member.inherited());
        assert_eq!(member.site().file, sdk_file);
        assert_eq!(
            member.site().name_range,
            word_range(DEMO_DTS, inherited, 0),
            "{inherited} keeps the SDK declaration's token"
        );
        let cursor = one(
            semantics.def_at(sdk_file, member.site().name_range.start()),
            inherited,
        );
        assert_eq!(cursor.site(), member.site());
    }

    // The SDK declaration itself is answerable directly, through `def_at` on
    // its own file, and it reports the same members as its own.
    let sdk_decl = declared_at(&semantics, sdk_file, DEMO_DTS, "SdkBase", 0);
    let sdk_set = member_set(semantics.members_of(&sdk_decl), "SdkBase");
    assert_eq!(names(&sdk_set), ["sdkField", "sdkMethod"]);
    assert!(sdk_set.members().iter().all(|member| !member.inherited()));
    for member in sdk_set.members() {
        assert_eq!(member.site(), member_named(&set, member.name()).site());
        let cursor = one(
            semantics.def_at(sdk_file, member.site().name_range.start()),
            member.name(),
        );
        assert_eq!(cursor.site(), member.site());
    }
}

/// A whole imported module's surface is answerable without a declaration: its
/// owner is `None` and its members are the names the module publishes.
#[test]
fn a_whole_module_surface_answers_its_public_members() {
    const LIB: &str = "/semantics-members/project/entry/src/main/ets/pages/lib.ets";
    const LIB_SOURCE: &str = "export class A {}\nexport interface B {\n  value: number;\n}\n";
    let fixture = ProjectFixture::new(
        &[(Path::new(LIB), LIB_SOURCE)],
        Path::new(PAGE),
        "import * as lib from './lib';\nexport const use = lib;\n",
    );
    let snapshot = fixture.snapshot();
    let lib_file = snapshot
        .file_id_for_path(Path::new(LIB))
        .expect("the library module is published");
    let semantics = snapshot.semantics();
    let set = member_set(semantics.module_members(lib_file), "lib");
    assert_eq!(set.owner(), &MemberOwner::Module);
    assert_eq!(names(&set), ["A", "B"]);
    assert!(set.complete());
    assert_eq!(member_named(&set, "B").kind(), ItemKind::Interface);
    for member in set.members() {
        let cursor = one(
            semantics.def_at(lib_file, member.site().name_range.start()),
            member.name(),
        );
        assert_eq!(cursor.site(), member.site());
    }
}

// ------------------------------------------------------- boundaries/failures

/// An unresolved base makes an absent member name unprovable: the set is
/// incomplete and absence is a reason, not a fabricated "no such member".
#[test]
fn an_incomplete_surface_makes_absence_unprovable() {
    let source = "class Sub extends Missing {\n  own: number;\n}\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let sub = declared_at(&semantics, file, source, "Sub", 0);
    let set = member_set(semantics.members_of(&sub), "Sub");
    assert_eq!(names(&set), ["own"]);
    assert!(!set.complete());
    assert!(set.degraded().contains(&Degradation::UnresolvedBase));
    assert_eq!(
        set.lookup("absent"),
        MemberLookup::Absent(Absent::Partial(PARTIAL_MEMBER_SURFACE))
    );
    assert_eq!(member_named(&set, "own").kind(), ItemKind::Field);
}

/// An empty body answers an empty complete set; a recovered body answers what
/// the parser recorded instead of panicking.
#[test]
fn empty_and_recovered_bodies_answer_without_fabricating() {
    let (snapshot, file) = fixture("class Empty {}\n");
    let semantics = snapshot.semantics();
    let empty = declared_at(&semantics, file, "class Empty {}\n", "Empty", 0);
    let set = member_set(semantics.members_of(&empty), "Empty");
    assert!(set.members().is_empty());
    assert!(set.complete());
    assert_eq!(
        set.lookup("anything"),
        MemberLookup::Absent(Absent::NoBinding)
    );

    // A missing closing brace is recovered input: the members the parser did
    // record are answered, and nothing is invented for the rest.
    let recovered = "struct Broken {\n  field: number;\n";
    let (snapshot, file) = fixture(recovered);
    let semantics = snapshot.semantics();
    let broken = declared_at(&semantics, file, recovered, "Broken", 0);
    let set = member_set(semantics.members_of(&broken), "Broken");
    assert_eq!(names(&set), ["field"]);
}

/// CRLF and non-ASCII text keep every member site exact.
#[test]
fn crlf_and_non_ascii_text_keep_member_sites_exact() {
    let source =
        "// 注释：Ünïcode\r\nstruct Crlf {\r\n  alpha: number;\r\n  beta(): void {}\r\n}\r\n";
    let (snapshot, file) = fixture(source);
    let semantics = snapshot.semantics();
    let crlf = declared_at(&semantics, file, source, "Crlf", 0);
    let set = member_set(semantics.members_of(&crlf), "Crlf");
    assert_eq!(names(&set), ["alpha", "beta"]);
    for member in set.members() {
        assert_eq!(
            member.site(),
            DefSite {
                file,
                name_range: word_range(source, member.name(), 0)
            }
        );
        let cursor = one(
            semantics.def_at(file, member.site().name_range.start()),
            member.name(),
        );
        assert_eq!(cursor.site(), member.site());
    }
}

/// A facade built over an existing graph reuses that graph: the member query
/// adds no `ModuleGraphLoad` execution, only hits, so a consumer that already
/// owns the request graph does not pay for a second one.
#[test]
fn a_facade_over_an_existing_graph_reuses_its_loads() {
    let source = "struct Point {\n  x: number;\n}\n";
    let (snapshot, file) = fixture(source);
    let path = snapshot.path(file).expect("the fixture has a path");
    let graph = ModuleGraph::new(&snapshot);
    assert!(graph.load(&path).is_some(), "the fixture module loads");
    let before = snapshot
        .query_counters()
        .snapshot_of(QueryKind::ModuleGraphLoad);
    let semantics = Semantics::with_graph(&snapshot, &graph);
    let point = declared_at(&semantics, file, source, "Point", 0);
    let set = member_set(semantics.members_of(&point), "Point");
    assert_eq!(names(&set), ["x"]);
    let after = snapshot
        .query_counters()
        .snapshot_of(QueryKind::ModuleGraphLoad);
    assert_eq!(
        after.executions, before.executions,
        "a facade over an existing graph builds no second graph"
    );
    assert!(
        after.hits > before.hits,
        "the member query reads the shared graph's load"
    );
}

// ------------------------------------------------------- identity/lifecycle

/// Every handle minted under one generation is stale under the next, and the
/// same generation still answers its own handles.
#[test]
fn member_handles_from_another_generation_are_stale() {
    let mut host = AnalysisHost::new(empty_project(PROJECT_DIGEST), Arc::new(SdkModel::empty()));
    let source = "struct Point {\n  x: number;\n}\n";
    host.open(Document::new(DEFAULT_URI, 1, source));
    let first = host.snapshot();
    let path = uri_to_path(DEFAULT_URI).expect("the fixture URI is a path");
    let file = first.file_id_for_path(&path).expect("the file id");
    let first_semantics = first.semantics();
    let point = declared_at(&first_semantics, file, source, "Point", 0);
    let set = member_set(first_semantics.members_of(&point), "Point");
    let x = member_named(&set, "x").clone();

    host.open(Document::new(
        DEFAULT_URI,
        2,
        "struct Point {\n  x: number;\n  y: number;\n}\n",
    ));
    let second = host.snapshot();
    let second_semantics = second.semantics();
    assert_ne!(first_semantics.version(), second_semantics.version());

    // The handle's generation still answers it.
    assert_eq!(
        names(&member_set(first_semantics.members_of(&point), "Point")),
        ["x"]
    );
    // The next generation refuses instead of serving a stale range.
    assert_eq!(
        second_semantics.members_of(&point),
        Members::Absent(Absent::Stale)
    );
    assert_eq!(
        second_semantics.signature_of(&x),
        Signatures::Absent(Absent::Stale)
    );
    assert_eq!(
        second_semantics.type_of(&x),
        MemberType::Unknown(Absent::Stale)
    );
}

/// A member handle does not keep the parse alive: dropping the query session
/// must return the parse cache's refcounts to their baseline.
#[test]
fn a_member_handle_does_not_retain_the_parse() {
    let source = "struct Point {\n  x: number;\n  run(): void {}\n}\n";
    let (snapshot, file) = fixture(source);
    let parsed = snapshot.parse_id(file).expect("the fixture parses");
    let baseline = Arc::strong_count(&parsed);
    let (point, set) = {
        let semantics = snapshot.semantics();
        let point = declared_at(&semantics, file, source, "Point", 0);
        let set = member_set(semantics.members_of(&point), "Point");
        for member in set.members() {
            let _ = semantics.signature_of(member);
            let _ = semantics.type_of(member);
        }
        (point, set)
    };
    assert_eq!(
        Arc::strong_count(&parsed),
        baseline,
        "no member query may keep a syntax generation alive after its session ends"
    );
    // The handles are still values the snapshot's own query entry can answer
    // for; they hold no tree and no text.
    let semantics = snapshot.semantics();
    assert_eq!(
        semantics.members_of(&point).set().map(MemberSet::members),
        Some(set.members())
    );
}
