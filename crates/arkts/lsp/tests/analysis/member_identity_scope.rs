//! `R0-MEMBER-NESTED-CLASS-MERGE` / `R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`
//! / `R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`: the member-identity lane's
//! pins for the three families. Every residual this lane used to carry — the
//! nested static factory chain, the `this`/static scope split and the nested
//! ternary with a conditional-type result — is closed, so the last section pins
//! the answers those residuals used to deny rather than the denials.
//!
//! # What each pin is for
//!
//! 1. **The nested same-named class** (`nested_same_named_class_keeps_the_two_members_apart`):
//!    a class nested in a function is a statement-scope declaration, and a
//!    member model that walks only the document symbol tree sees no children of
//!    the function: `new Box()` inside `f` resolves to the *outer* class, the
//!    outer member's rename rewrites `inner.run()` (a wrong edit) and leaves the
//!    nested declaration stale. The reference keeps the two members apart —
//!    outer `{0,3}`, inner `{1,2}` — and so does this layer.
//! 2. **The namespace-member factory and the conditional construction**
//!    (`a_namespace_member_factorys_declared_result_is_read`,
//!    `a_conditional_construction_reads_its_constituent`): `NS.make()` reads the
//!    namespace member's declared result; `new (c ? A : B)()` reads the
//!    conditional's constituent.
//! 3. **The declared-type family** (`an_unreadable_annotation_is_proved_not_the_member`,
//!    `a_shadowed_type_parameter_is_proved_not_the_member`,
//!    `a_type_alias_is_followed_to_the_body_it_names`): every annotation that
//!    looks unreadable is either decided (an array / tuple / generic / promise /
//!    function type / `keyof` / `typeof` result is provably not the instance
//!    member; a type parameter is another symbol; a `type Alias = …` is followed
//!    to the body it names) or still refused. The dangerous direction is
//!    asserted directly in every pin: the access the declaration denies is
//!    **never** rewritten.
//!
//! # Reference evidence
//!
//! The exact `(file, occurrence)` sets quoted in each pin are the reference
//! implementation's answers over these fixtures, one program per shape; the two
//! installed reference builds agree character for character on every shape.
//!
//! Coverage per the repository test contract: success (each decided shape, with
//! the applied text spelled out), contrast (the outer and nested same-named
//! members do not merge; a conditional over structurally **different** classes
//! keeps both constituents), boundary (a shield parameter, a type alias, a
//! shadowed type parameter) and failure (the access a declaration denies is
//! excluded, and the refusal message is never a partial set).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::rename::{prepare_rename, rename, rename_requires_complete_project};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

use arkts_lsp_test_support::answers::file_text;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_of;

const NEW_NAME: &str = "renamed";

// ------------------------------------------------------------------- the project

struct Project {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
    root: PathBuf,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let project_root = temp.path().to_path_buf();
        let root = project_root.join("entry/src/main/ets");
        std::fs::create_dir_all(&root).expect("the source root");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: project_root.clone(),
            workspace_uri: path_to_uri(&project_root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: project_root.join("entry"),
                source_root: root.clone(),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "member-identity-scope".to_string(),
        });
        Project {
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
            _temp: temp,
            root,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn uri(&self, name: &str) -> String {
        path_to_uri(&self.path(name))
    }

    fn open(&mut self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::write(&path, text).expect("write the fixture file");
        self.host
            .open(Document::from_path(path_to_uri(&path), &path, 1, text));
    }

    /// The production preload with a non-vacuous precondition: the fixture must
    /// enumerate and load real targets, or "complete table" would be a lie.
    fn preload(&mut self) {
        self.host.preload_project();
        let completeness = self.host.input_completeness();
        assert!(
            completeness.targets > 0 && completeness.loaded == completeness.targets,
            "the preload must enumerate and load real targets: {completeness:?}"
        );
        assert!(self.host.project_inputs_complete(), "{completeness:?}");
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// A one-file fixture, written and opened, with the project preloaded.
fn one_file(text: &str) -> Project {
    let mut project = Project::new();
    project.open("lib.ets", text);
    project.preload();
    project
}

/// A multi-file fixture, every file written and opened, with the project
/// preloaded.
fn project_of(files: &[(&str, &str)]) -> Project {
    let mut project = Project::new();
    for (name, text) in files {
        project.open(name, text);
    }
    project.preload();
    project
}

// `file_text`, `offset_of` and `position_of` are the shared harness's
// implementations (see the imports above).

/// The `(file, occurrence)` set the rename from `rel`'s `run#occurrence`
/// answers, or `None` when that caret answers no rename at all.
fn pairs_at(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    occurrence: usize,
) -> Option<Vec<(String, usize)>> {
    let text = file_text(files, rel);
    let answer = rename(
        &project.snapshot(),
        &project.uri(rel),
        position_of(text, "run", occurrence),
        NEW_NAME,
    )
    .unwrap_or_else(|error| panic!("{rel} caret {occurrence}: the rename refused: {error:?}"));
    let edit = answer?;
    let mut pairs = Vec::new();
    for (uri, edits) in edit.changes.expect("changes are keyed per document") {
        let name = uri
            .as_str()
            .rsplit('/')
            .next()
            .expect("a file name")
            .to_string();
        let per_file = file_text(files, &name);
        for edit in edits {
            let offset = byte_offset(per_file, edit.range.start);
            let index = (0..per_file.matches("run").count())
                .find(|index| offset_of(per_file, "run", *index) == offset)
                .unwrap_or_else(|| panic!("the edit at {offset} of {name} is no `run` occurrence"));
            pairs.push((name.clone(), index));
        }
    }
    pairs.sort();
    pairs.dedup();
    Some(pairs)
}

/// The `(file, occurrence)` set of a multi-file expected answer.
fn pairs_multi(entries: &[(&str, usize)]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = entries
        .iter()
        .map(|(name, occurrence)| ((*name).to_string(), *occurrence))
        .collect();
    pairs.sort();
    pairs
}

/// The rename from `rel`'s `run#occurrence`, applied to `target`'s text.
fn applied_at(
    project: &Project,
    rel: &str,
    target: &str,
    files: &[(&str, &str)],
    occurrence: usize,
) -> String {
    let text = file_text(files, rel);
    let edit = rename(
        &project.snapshot(),
        &project.uri(rel),
        position_of(text, "run", occurrence),
        NEW_NAME,
    )
    .expect("the rename is answered")
    .expect("the rename resolves");
    let target_text = file_text(files, target);
    let uri = project.uri(target);
    let mut edits = edit
        .changes
        .as_ref()
        .and_then(|changes| changes.get(&uri.parse().expect("uri")).cloned())
        .unwrap_or_default();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    let mut out = target_text.to_string();
    for edit in edits.iter().rev() {
        out.replace_range(
            byte_offset(target_text, edit.range.start)..byte_offset(target_text, edit.range.end),
            &edit.new_text,
        );
    }
    out
}

/// The access caret answers `NO_RENAME_INFO` in a multi-file fixture:
/// `prepareRename` is `None` and the rename answers nothing.
fn assert_caret_refuses_at(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    occurrence: usize,
) {
    let at = position_of(file_text(files, rel), "run", occurrence);
    assert_eq!(
        prepare_rename(&project.snapshot(), &project.uri(rel), at),
        None,
        "{rel} run#{occurrence}: prepareRename must advertise nothing"
    );
    assert_eq!(
        rename(&project.snapshot(), &project.uri(rel), at, NEW_NAME),
        Ok(None),
        "{rel} run#{occurrence}: and the rename must answer nothing"
    );
}

// --------------------------------------------------------------------- positions

// `offset_of` and `position_of` are the shared harness's implementations (see
// the imports above): the coordinate conversion is the production
// `LineIndex`'s.

fn byte_offset(source: &str, position: lsp_types::Position) -> usize {
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (at, character) in source.char_indices() {
        if line == position.line {
            break;
        }
        if character == '\n' {
            line += 1;
            line_start = at + 1;
        }
    }
    let mut units = 0u32;
    for (at, character) in source[line_start..].char_indices() {
        if units >= position.character {
            return line_start + at;
        }
        units += character.len_utf16() as u32;
    }
    source.len()
}

// ----------------------------------------------------------------------- answers

/// The `(file, occurrence)` set the rename from `needle#occurrence` answers, or
/// `None` when the access caret answers no rename at all.
fn pairs_from(text: &str, occurrence: usize) -> Option<Vec<(String, usize)>> {
    let project = one_file(text);
    let uri = project.uri("lib.ets");
    let answer = rename(
        &project.snapshot(),
        &uri,
        position_of(text, "run", occurrence),
        NEW_NAME,
    )
    .unwrap_or_else(|error| panic!("caret {occurrence}: the rename refused: {error:?}"));
    let edit = answer?;
    let mut pairs = Vec::new();
    for (_, edits) in edit.changes.expect("changes are keyed per document") {
        for edit in edits {
            let offset = byte_offset(text, edit.range.start);
            let index = (0..text.matches("run").count())
                .find(|index| offset_of(text, "run", *index) == offset)
                .unwrap_or_else(|| panic!("an edit is no occurrence of the needle"));
            pairs.push(("lib.ets".to_string(), index));
        }
    }
    pairs.sort();
    pairs.dedup();
    Some(pairs)
}

fn pairs(entries: &[usize]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = entries
        .iter()
        .map(|occurrence| ("lib.ets".to_string(), *occurrence))
        .collect();
    pairs.sort();
    pairs
}

/// Whether `text` declares `run` on `Box` and nothing else needs rewriting:
/// `run`'s occurrences that the edit set does **not** contain keep their
/// spelling.
fn applied_pairs(text: &str, occurrence: usize) -> (String, Vec<(String, usize)>) {
    let project = one_file(text);
    let uri = project.uri("lib.ets");
    let edit = rename(
        &project.snapshot(),
        &uri,
        position_of(text, "run", occurrence),
        NEW_NAME,
    )
    .expect("the rename is answered")
    .expect("the rename resolves");
    let mut edits = edit
        .changes
        .as_ref()
        .and_then(|changes| changes.get(&uri.parse().expect("uri")).cloned())
        .unwrap_or_default();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    let mut out = text.to_string();
    for edit in edits.iter().rev() {
        out.replace_range(
            byte_offset(text, edit.range.start)..byte_offset(text, edit.range.end),
            &edit.new_text,
        );
    }
    (out, pairs_from(text, occurrence).expect("answered"))
}

/// The access caret answers `NO_RENAME_INFO`: `prepareRename` is `None` and the
/// rename answers nothing.
fn assert_access_caret_refuses(text: &str, occurrence: usize) {
    let project = one_file(text);
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(text, "run", occurrence),
        ),
        None,
        "the access caret (occurrence {occurrence}) advertises no rename"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(text, "run", occurrence),
            NEW_NAME,
        ),
        Ok(None),
        "and answers no rename"
    );
}

// ---------------------------------------------------------------------- fixtures

/// REFERENCE `NESTED_SAME_NAME`: outer `{0,3}`, inner `{1,2}`.
const NESTED_SAME_NAME: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction f() {\n  class Box {\n    run(): number { return 2; }\n  }\n  const inner = new Box();\n  return inner.run();\n}\nconst outer = new Box();\nouter.run();\n";

/// The same nesting inside a **method body**. Reference: outer `{0,3}`, inner
/// `{1,2}`.
const NESTED_METHOD: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  go() {\n    class Box {\n      run(): number { return 2; }\n    }\n    const inner = new Box();\n    return inner.run();\n  }\n}\nconst outer = new Box();\nouter.run();\n";

/// The same nesting inside a **namespace**. Reference: outer `{0,3}`, inner
/// `{1,2}`.
const NESTED_NAMESPACE: &str = "class Box {\n  run(): number { return 1; }\n}\nnamespace N {\n  class Box {\n    run(): number { return 2; }\n  }\n  export const inner = new Box();\n  export const a = inner.run();\n}\nconst outer = new Box();\nouter.run();\n";

/// The inner body is a **class expression** bound to a statement-scope name.
/// Reference: outer `{0,3}`, inner `{1,2}`.
const NESTED_CLASS_EXPRESSION: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction f() {\n  const Box = class {\n    run(): number { return 2; }\n  };\n  const inner = new Box();\n  return inner.run();\n}\nconst outer = new Box();\nouter.run();\n";

/// Two levels of nesting. Reference: `{0,5}` / `{1,4}` / `{2,3}`.
const TWO_LEVELS: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction outer() {\n  class Box {\n    run(): number { return 2; }\n  }\n  function inner() {\n    class Box {\n      run(): number { return 3; }\n    }\n    const innermost = new Box();\n    return innermost.run();\n  }\n  const mid = new Box();\n  return mid.run();\n}\nconst top = new Box();\ntop.run();\n";

/// Three scopes with the same member name. Reference: `{0,5}` / `{1,4}` /
/// `{2,3}`.
const THREE_SCOPES: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction f() {\n  class Box {\n    run(): number { return 2; }\n  }\n  {\n    class Box {\n      run(): number { return 3; }\n    }\n    const c = new Box();\n    c.run();\n  }\n  const b = new Box();\n  b.run();\n}\nconst a = new Box();\na.run();\n";

/// A nested **interface**: the outer and inner members stay apart. Reference:
/// `{0,1}` / `{2,3}`.
const NESTED_INTERFACE: &str = "interface Box {\n  run(): void;\n}\nfunction use(b: Box) { b.run(); }\nfunction f() {\n  interface Box {\n    run(): void;\n  }\n  function useInner(b: Box) { b.run(); }\n}\n";

/// A nested body whose member is **static**. Reference: `{0,3}` / `{1,2}`.
const NESTED_STATIC: &str = "class Box {\n  static run(): number { return 1; }\n}\nfunction f() {\n  class Box {\n    static run(): number { return 2; }\n  }\n  return Box.run();\n}\nconst outer = Box.run();\n";

/// REFERENCE `NS_FACTORY`: both carets `{0,1}`.
const NS_FACTORY: &str = "class Box {\n  run(): number { return 1; }\n}\nnamespace NS {\n  export function make(): Box { return new Box(); }\n}\nconst a = NS.make().run();\n";

/// The namespace-member factory behind an `export *` barrel. Reference:
/// `{lib#0, page#0}`.
const NS_BARREL_LIB: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport namespace NS {\n  export function make(): Box { return new Box(); }\n}\n";
const NS_BARREL_MID: &str = "export * from './lib';\n";
const NS_BARREL_PAGE: &str = "import { NS } from './mid';\nconst a = NS.make().run();\n";

/// A namespace factory whose declared result is a body from another file.
/// Reference: `{lib#0, page#0}`.
const NS_CROSS_LIB: &str = "export class Box {\n  run(): number { return 1; }\n}\n";
const NS_CROSS_PAGE: &str = "import { Box } from './lib';\nnamespace NS {\n  export function make(): Box { return new Box(); }\n}\nconst a = NS.make().run();\n";

/// REFERENCE `TERNARY_NEW`: `A.run` `{0,2}`, `B.run` `{1}`, the access `{0,2}`.
const TERNARY_NEW: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\ndeclare const c: boolean;\nconst x = new (c ? A : B)().run();\n";

/// REFERENCE `TERNARY_DISTINCT`: the two member signatures differ, so the
/// conditional stays a union — `A.run` `{0,2}`, `B.run` `{1,2}`.
const TERNARY_DISTINCT: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): string { return \"x\"; }\n}\ndeclare const c: boolean;\nconst x = new (c ? A : B)().run();\n";

/// REFERENCE `TERNARY_IN_RETURN`: the same conditional inside a function with no
/// annotation — `A.run` `{0,2}`, `B.run` `{1}`, the access `{0,2}`.
const TERNARY_IN_RETURN: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\ndeclare const c: boolean;\nfunction make() { return new (c ? A : B)(); }\nconst x = make().run();\n";

/// REFERENCE `TERNARY_UNRELATED`: one branch declares no `run`, so the access is
/// not the member's — `A.run` `{0}`, the access `NO_RENAME_INFO` (TS2339).
const TERNARY_UNRELATED: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  other(): number { return 2; }\n}\ndeclare const c: boolean;\nconst x = new (c ? A : B)().run();\n";

/// A nested class's **static** factory chain, whose declared result is the
/// nested body. Reference: outer `{0,3}` / inner `{1,2}`.
const NESTED_STATIC_FACTORY: &str = "class Box {\n  run(): number { return 1; }\n  static make(): Box { return new Box(); }\n}\nfunction f() {\n  class Box {\n    run(): number { return 2; }\n    static make(): Box { return new Box(); }\n  }\n  return Box.make().run();\n}\nconst outer = new Box();\nouter.run();\n";

/// A nested conditional construction. Reference: `A.run` `{0,3}`, `B.run` `{1}`,
/// `C.run` `{2}`, the access `{0,3}`.
const TERNARY_NESTED: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\nclass C {\n  run(): number { return 3; }\n}\ndeclare const c: boolean;\ndeclare const d: boolean;\nconst x = new (c ? (d ? A : B) : C)().run();\n";

/// A **conditional type** result annotation. Reference: `A.run` `{0}`, `B.run`
/// `{1,2}`.
const CONDITIONAL_TYPE: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\ntype R = boolean extends true ? A : B;\nfunction make(): R { return new A(); }\nconst x = make().run();\n";

/// REFERENCE `GENERIC_SHADOW`: the member's caret `{0}`, the access
/// `NO_RENAME_INFO` (TS2339).
const GENERIC_SHADOW: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make<Box>(x: Box): Box { return x; }\nconst a = make(1).run();\n";

/// REFERENCE `ALIAS_OTHER_BODY_BOX`: `Box.run` `{0}`, `Other.run` `{1,2}`.
const ALIAS_OTHER_BODY_BOX: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\ntype Alias = Other;\nfunction make(): Alias { return new Box(); }\nconst a = make().run();\n";

/// A factory whose **declared** result is `Box[]` while its body returns a
/// `Box`. Occurrences of `run`: `` the member declaration, `` the access
/// the array declaration **denies** (`make.run`), `` the typed access
/// (`box.run()`, with `box: Box`).
const DENIED_ACCESS_ARRAY: &str = "class Box {\n  run(): void {}\n}\nfunction make(): Box[] {\n  return [new Box()];\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The same with a `Promise<Box>` declared result, same occurrence numbering.
const DENIED_ACCESS_PROMISE: &str = "class Box {\n  run(): void {}\n}\nfunction make(): Promise<Box> {\n  return Promise.resolve(new Box());\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// A factory whose **declared** result is `annotation` while its body returns
/// `new Box()`, a same-named parameter shield, and an unrelated construction.
/// Occurrences of `run`: `` the member declaration, `` the shield, `` the
/// shielded `make.run`, `` `b.run`.
fn annotated_factory(annotation: &str) -> String {
    format!(
        "class Box {{\n  run(): number {{ return 1; }}\n}}\nfunction make(): {annotation} {{ return new Box(); }}\nfunction f(run: number) {{\n  return make().run();\n}}\nconst b = new Box();\nb.run();\n"
    )
}

/// `typeof Box` where the class has a **static** member. Occurrences of `run`:
/// `` the member declaration, `` the shield, `` the denied
/// `make.run`, `` `b.run`.
const TYPEOF_STATIC: &str = "class Box {\n  run(): number { return 1; }\n  static create(): Box { return new Box(); }\n}\nfunction make(): typeof Box { return Box; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `type Alias = Box[]`: the alias is followed one step and stays unreadable as
/// an instance. Occurrences as above.
const ALIAS_BOX_ARRAY: &str = "class Box {\n  run(): number { return 1; }\n}\ntype Alias = Box[];\nfunction make(): Alias { return [new Box()]; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

// ------------------------------------------------------------------------- pins

/// **`R0-MEMBER-NESTED-CLASS-MERGE`**: a class nested in a function is a
/// statement-scope declaration, so `new Box()` inside `f` is the **inner** body
/// and `inner.run()` is not the outer member's spelling.
///
/// A member model that walks only the document symbol tree sees no children of
/// a function: the inner body is invisible, `new Box()` resolves to the outer
/// class, and the outer member's rename answers `{0,2,3}` — it rewrites
/// `inner.run()` and leaves the nested `run` declaration stale, i.e. an edit
/// that produces broken code. The reference answers outer `{0,3}` / inner
/// `{1,2}`, and so does this layer.
#[test]
fn nested_same_named_class_keeps_the_two_members_apart() {
    assert_eq!(
        pairs_from(NESTED_SAME_NAME, 0),
        Some(pairs(&[0, 3])),
        "the outer member's set is its declaration and `outer.run()` — never the nested class's"
    );
    assert_eq!(
        pairs_from(NESTED_SAME_NAME, 1),
        Some(pairs(&[1, 2])),
        "and the nested member answers its own declaration and its own access"
    );
    assert_eq!(
        pairs_from(NESTED_SAME_NAME, 3),
        Some(pairs(&[0, 3])),
        "the outer access caret answers the outer member, not the merged set"
    );
    let (applied, _) = applied_pairs(NESTED_SAME_NAME, 0);
    assert_eq!(
        applied,
        NESTED_SAME_NAME
            .replace(
                "run(): number { return 1; }",
                "renamed(): number { return 1; }"
            )
            .replace("outer.run()", "outer.renamed()"),
        "the applied text keeps the nested `run` declaration and `inner.run()` intact"
    );
}

/// The same contract in a **method body**, a **namespace** and a **class
/// expression**: reference outer `{0,3}` / inner `{1,2}` for each.
#[test]
fn a_nested_class_stays_apart_in_a_method_a_namespace_and_a_class_expression() {
    for (label, text) in [
        ("method", NESTED_METHOD),
        ("namespace", NESTED_NAMESPACE),
        ("class expression", NESTED_CLASS_EXPRESSION),
    ] {
        for (caret, expected) in [
            (0usize, pairs(&[0, 3])),
            (1, pairs(&[1, 2])),
            (2, pairs(&[1, 2])),
            (3, pairs(&[0, 3])),
        ] {
            assert_eq!(
                pairs_from(text, caret),
                Some(expected),
                "{label}: the nested and outer members stay apart (caret {caret})"
            );
        }
    }
}

/// Two levels of nesting and a third scope: every member answers its own set,
/// reference `{0,5}` / `{1,4}` / `{2,3}` for each shape.
#[test]
fn two_levels_and_three_scopes_keep_every_member_apart() {
    for (label, text) in [("two levels", TWO_LEVELS), ("three scopes", THREE_SCOPES)] {
        for (caret, expected) in [
            (0usize, pairs(&[0, 5])),
            (1, pairs(&[1, 4])),
            (2, pairs(&[2, 3])),
            (3, pairs(&[2, 3])),
            (4, pairs(&[1, 4])),
            (5, pairs(&[0, 5])),
        ] {
            assert_eq!(
                pairs_from(text, caret),
                Some(expected),
                "{label}: every member answers its own declaration and access (caret {caret})"
            );
        }
    }
}

/// A nested **interface** and a nested body whose member is **static**: both
/// stay apart, and the static side is not confused with the instance side.
/// Reference: interface `{0,1}` / `{2,3}`, static `{0,3}` / `{1,2}`.
#[test]
fn a_nested_interface_and_a_nested_static_member_stay_apart() {
    for (caret, expected) in [
        (0usize, pairs(&[0, 1])),
        (1, pairs(&[0, 1])),
        (2, pairs(&[2, 3])),
        (3, pairs(&[2, 3])),
    ] {
        assert_eq!(
            pairs_from(NESTED_INTERFACE, caret),
            Some(expected),
            "a nested interface keeps the two members apart (caret {caret})"
        );
    }
    for (caret, expected) in [
        (0usize, pairs(&[0, 3])),
        (1, pairs(&[1, 2])),
        (2, pairs(&[1, 2])),
        (3, pairs(&[0, 3])),
    ] {
        assert_eq!(
            pairs_from(NESTED_STATIC, caret),
            Some(expected),
            "a nested static member stays on its own side and scope (caret {caret})"
        );
    }
}

/// **`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`**: a namespace member's
/// declared result is read.
///
/// Reference: `NS.make().run()` puts the access in `Box.run`'s set from every
/// caret (`{0,1}`).
#[test]
fn a_namespace_member_factorys_declared_result_is_read() {
    assert_eq!(
        pairs_from(NS_FACTORY, 0),
        Some(pairs(&[0, 1])),
        "the namespace factory's declared result is `Box`"
    );
    assert_eq!(
        pairs_from(NS_FACTORY, 1),
        Some(pairs(&[0, 1])),
        "from the access caret as well"
    );
    let (applied, _) = applied_pairs(NS_FACTORY, 0);
    assert_eq!(
        applied,
        NS_FACTORY
            .replace("run(): number", "renamed(): number")
            .replace("run();", "renamed();"),
        "the applied text rewrites both the declaration and `NS.make().run()`"
    );
}

/// **`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`**: a conditional
/// construction reads its constituent.
///
/// Reference: with two classes whose member headers are identical the
/// conditional's type is the **first** constituent — `A.run`'s caret answers
/// `{0,2}`, `B.run`'s caret answers `{1}` alone (the access is not B's), and the
/// access caret answers `{0,2}`. Applied text keeps `B.run` and rewrites the
/// access. The same holds when the construction sits inside a body's `return`
/// with no annotation, while a branch that declares no `run` takes the access
/// out of the set.
#[test]
fn a_conditional_construction_reads_its_constituent() {
    assert_eq!(
        pairs_from(TERNARY_NEW, 0),
        Some(pairs(&[0, 2])),
        "the conditional construction reads A"
    );
    assert_eq!(
        pairs_from(TERNARY_NEW, 1),
        Some(pairs(&[1])),
        "and B's own caret answers B's declaration alone"
    );
    assert_eq!(
        pairs_from(TERNARY_NEW, 2),
        Some(pairs(&[0, 2])),
        "the access caret answers the constituent the reference names"
    );
    let (applied, _) = applied_pairs(TERNARY_NEW, 0);
    assert_eq!(
        applied,
        TERNARY_NEW
            .replace(
                "run(): number { return 1; }",
                "renamed(): number { return 1; }"
            )
            .replace(".run();", ".renamed();"),
        "the applied text rewrites A's declaration and the access, never B's"
    );
    assert_eq!(
        pairs_from(TERNARY_IN_RETURN, 0),
        Some(pairs(&[0, 2])),
        "a conditional construction inside a body's `return` is read too"
    );
    assert_eq!(
        pairs_from(TERNARY_IN_RETURN, 2),
        Some(pairs(&[0, 2])),
        "from the access caret as well"
    );
    assert_eq!(
        pairs_from(TERNARY_UNRELATED, 0),
        Some(pairs(&[0])),
        "a branch that declares no `run` takes the access out of the set"
    );
    assert_access_caret_refuses(TERNARY_UNRELATED, 1);
}

/// **`R0-MEMBER-NAMESPACE-FACTORY-AND-TERNARY-NEW`**, contrast: when the
/// branches' member headers **differ** the conditional keeps its constituents,
/// so the access belongs to both members.
///
/// Reference: `class A { run(): number } class B { run(): string }` →
/// `A.run` `{0,2}`, `B.run` `{1,2}`. This is the shape that forbids answering
/// the first constituent unconditionally: a reader that did would drop the
/// access from `B.run`'s set — a silent partial edit.
#[test]
fn a_conditional_over_distinct_shapes_keeps_both_constituents() {
    assert_eq!(
        pairs_from(TERNARY_DISTINCT, 0),
        Some(pairs(&[0, 2])),
        "A.run answers its declaration and the access"
    );
    assert_eq!(
        pairs_from(TERNARY_DISTINCT, 1),
        Some(pairs(&[1, 2])),
        "B.run answers its declaration and the access too"
    );
}

/// A namespace member's declared result is read through an `export *` barrel
/// and across files. Reference: `{lib#0, page#0}` for both.
#[test]
fn a_namespace_member_factory_is_read_through_a_barrel_and_across_files() {
    let barrel = [
        ("lib.ets", NS_BARREL_LIB),
        ("mid.ets", NS_BARREL_MID),
        ("page.ets", NS_BARREL_PAGE),
    ];
    let project = project_of(&barrel);
    let expected = pairs_multi(&[("lib.ets", 0), ("page.ets", 0)]);
    for (rel, caret) in [("lib.ets", 0usize), ("page.ets", 0)] {
        assert_eq!(
            pairs_at(&project, rel, &barrel, caret),
            Some(expected.clone()),
            "the `export *` barrel still resolves `NS.make()` ({rel} caret {caret})"
        );
    }

    let cross = [("lib.ets", NS_CROSS_LIB), ("page.ets", NS_CROSS_PAGE)];
    let project = project_of(&cross);
    let expected = pairs_multi(&[("lib.ets", 0), ("page.ets", 0)]);
    for (rel, caret) in [("lib.ets", 0usize), ("page.ets", 0)] {
        assert_eq!(
            pairs_at(&project, rel, &cross, caret),
            Some(expected.clone()),
            "a namespace factory whose result comes from another file ({rel} caret {caret})"
        );
    }
}

/// **`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`**: an annotation whose value
/// is provably not the body's instance is decided, not refused.
///
/// Reference (identical for every annotation below): the member's caret answers
/// its declaration and the unrelated `b.run()` (`{0,3}`), the shield keeps
/// `{1}`, and the access caret is `NO_RENAME_INFO` (TS2339 for the container
/// types). Reading the body's `return` as the declaration's instance would
/// answer `{0,2,3}` and rewrite the access the declaration denies. Every
/// iteration asserts the applied text keeps the access: no annotation this
/// layer mis-reads may prove an instance the declaration denies.
#[test]
fn an_unreadable_annotation_is_proved_not_the_member() {
    for (label, annotation) in [
        ("Box[]", "Box[]"),
        ("Array<Box>", "Array<Box>"),
        ("[Box]", "[Box]"),
        ("Promise<Box>", "Promise<Box>"),
        ("() => Box", "() => Box"),
        ("keyof Box", "keyof Box"),
        ("typeof Box", "typeof Box"),
    ] {
        let text = annotated_factory(annotation);
        // Occurrences: the member, the shield, the access, `b.run`.
        assert_eq!(
            pairs_from(&text, 0),
            Some(pairs(&[0, 3])),
            "`{label}`: the member's caret answers its declaration and `b.run()`"
        );
        assert_eq!(
            pairs_from(&text, 3),
            Some(pairs(&[0, 3])),
            "`{label}`: and the `b.run()` caret answers the same set"
        );
        assert_eq!(
            pairs_from(&text, 1),
            Some(pairs(&[1])),
            "`{label}`: the shield keeps its own rename"
        );
        assert_access_caret_refuses(&text, 2);
        let (applied, _) = applied_pairs(&text, 0);
        assert!(
            applied.contains("make().run()"),
            "`{label}`: the applied text keeps `make().run()` — the access the declaration denies"
        );
        assert!(
            applied.contains("b.renamed()"),
            "`{label}`: and rewrites the receiver that *is* the body's instance"
        );
    }
}

/// **`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`**, the mixed-access shape:
/// an unreadable annotation must never let the body's `return` prove an instance
/// the declaration denies, **including when a legitimate typed access shares the
/// file**.
///
/// In these fixtures the denied access is occurrence `` (`make.run`) and a
/// legitimate typed access is `` (`box.run` with `box: Box`). The reference
/// answers ` → {0,2}`, ` → NO_RENAME_INFO`, ` → {0,2}`: the member's own
/// rename rewrites the declaration and the typed access and leaves the denied
/// access alone — the invariant this pin states on `` directly.
///
/// The distinction matters because `` (`box.run`) is a token the reference
/// **does** rename, so only refusing the whole rename would keep an assertion on
/// it green. The denied token is ``.
#[test]
fn an_unreadable_annotation_never_rewrites_the_denied_access() {
    for (label, text) in [
        ("Box[]", DENIED_ACCESS_ARRAY),
        ("Promise<Box>", DENIED_ACCESS_PROMISE),
    ] {
        assert_eq!(
            pairs_from(text, 0),
            Some(pairs(&[0, 2])),
            "`{label}`: the declaration's rename answers the declaration and the typed access"
        );
        assert_eq!(
            pairs_from(text, 2),
            Some(pairs(&[0, 2])),
            "`{label}`: the typed access `box.run()` is the member's"
        );
        assert_access_caret_refuses(text, 1);
        let (applied, _) = applied_pairs(text, 0);
        assert!(
            applied.contains("make().run()"),
            "`{label}`: the applied text keeps `make().run()` — the access the annotation denies"
        );
        assert!(
            applied.contains("box.renamed()"),
            "`{label}`: and rewrites the typed access that *is* the body's instance"
        );
    }
}

/// **`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`**: a type parameter
/// shadowing the class name is another symbol.
///
/// Reference: `function make<Box>(x: Box): Box` makes the access
/// `make(1).run()` a `TS2339` — the member's caret answers its declaration alone
/// (`{0}`) and the access caret is `NO_RENAME_INFO`. Reading the shadowed
/// parameter as the class would answer `{0,1}`: a wrong edit.
#[test]
fn a_shadowed_type_parameter_is_proved_not_the_member() {
    assert_eq!(
        pairs_from(GENERIC_SHADOW, 0),
        Some(pairs(&[0])),
        "the shadowed type parameter's access is not the class member's"
    );
    assert_access_caret_refuses(GENERIC_SHADOW, 1);
    let (applied, _) = applied_pairs(GENERIC_SHADOW, 0);
    assert_eq!(
        applied,
        GENERIC_SHADOW.replace("run(): number", "renamed(): number"),
        "the applied text keeps `make(1).run()` — the return type is the parameter"
    );
}

/// **`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`**: a `type Alias = Other`
/// result is followed one step to the body it names.
///
/// Reference: `Box.run`'s caret answers `{0}` and `Other.run`'s caret answers
/// `{1,2}` — the alias makes the access `Other`'s. A reader that stopped at the
/// alias name would refuse, or, reading it as a shape, drop the access from
/// `Other.run`'s set (a partial edit).
#[test]
fn a_type_alias_is_followed_to_the_body_it_names() {
    assert_eq!(
        pairs_from(ALIAS_OTHER_BODY_BOX, 0),
        Some(pairs(&[0])),
        "`Alias = Other` makes the access Other's, so Box.run answers its declaration"
    );
    assert_eq!(
        pairs_from(ALIAS_OTHER_BODY_BOX, 1),
        Some(pairs(&[1, 2])),
        "and Other.run's caret answers the access"
    );
    assert_eq!(
        pairs_from(ALIAS_OTHER_BODY_BOX, 2),
        Some(pairs(&[1, 2])),
        "from the access caret as well"
    );
    let (applied, _) = applied_pairs(ALIAS_OTHER_BODY_BOX, 1);
    assert_eq!(
        applied,
        ALIAS_OTHER_BODY_BOX
            .replace(
                "class Other {\n  run(): number { return 2; }\n}",
                "class Other {\n  renamed(): number { return 2; }\n}"
            )
            .replace("make().run()", "make().renamed()"),
        "the applied text rewrites Other's declaration and the aliased access, never Box's"
    );
}

/// Two boundary shapes in the declared-type family: a `typeof Box` result where
/// the class also has a **static** member, and a `type Alias = Box[]`. In both
/// the reference's member caret answers its declaration and the unrelated
/// `b.run()` (`{0,3}`), the access the annotation denies is `NO_RENAME_INFO`,
/// and the applied text keeps it.
#[test]
fn a_typeof_with_a_static_member_and_an_array_alias_are_proved_not_the_member() {
    // `typeof Box` with a static member. Occurrences of `run`: `` the member,
    // `` the shield, `` `make.run`, `` `b.run`.
    assert_eq!(
        pairs_from(TYPEOF_STATIC, 0),
        Some(pairs(&[0, 3])),
        "`typeof Box` with a static member: the member's caret answers its declaration and `b.run()`"
    );
    assert_access_caret_refuses(TYPEOF_STATIC, 2);
    let (applied, _) = applied_pairs(TYPEOF_STATIC, 0);
    assert!(
        applied.contains("make().run()"),
        "`typeof Box`: the access its annotation denies is kept: {applied}"
    );

    // `type Alias = Box[]`.
    assert_eq!(
        pairs_from(ALIAS_BOX_ARRAY, 0),
        Some(pairs(&[0, 3])),
        "`type Alias = Box[]`: the alias is followed one step and answered `{{0,3}}`"
    );
    assert_access_caret_refuses(ALIAS_BOX_ARRAY, 2);
}

/// The member rename is answered against a **complete** table for these shapes:
/// `rename_requires_complete_project` is the safety gate the answered sets rely
/// on, and a shape that still needed the table would be a different contract.
/// This is a boundary pin: the decided shapes do not depend on the table's
/// completeness for their answer (the access is excluded by proof, not by
/// ignorance).
#[test]
fn a_decided_shape_does_not_need_the_table() {
    let array = annotated_factory("Box[]");
    for text in [NESTED_SAME_NAME, NS_FACTORY, TERNARY_NEW, array.as_str()] {
        let project = one_file(text);
        assert!(
            !rename_requires_complete_project(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(text, "run", 0),
            ),
            "the decided shape's rename is answerable without the completeness gate"
        );
    }
}

// ------------------------------------------- the unreadable-constituent family

/// `function make(): Box & any` — a **valid** program (the reference reports no
/// diagnostic). Reference: `Box.run`'s caret answers `{0,4}`,
/// `Other.run`'s caret `{1}`, and `make.run` (``) is `NO_RENAME_INFO`: the
/// access is `any`, so it names no symbol.
const INTERSECTION_ANY: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box & any { return new Box(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `Box & Missing` (`TS2304`). The reference answers exactly as for `& any`.
const INTERSECTION_MISSING: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box & Missing { return new Box(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `Box & Other & Missing`: the `Missing` constituent is **last**, so a reader
/// that stops at the first constituent that is the member's own body never
/// reads it. Reference: `Box.run` `{0,4}`, `Other.run` `{1}`, the access
/// `NO_RENAME_INFO`.
const INTERSECTION_THREE_MISSING: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box & Other & Missing { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `Box & unknown`: `unknown` is the intersection's identity, so the member
/// survives. Reference: `Box.run` `{0,3,4}`, `Other.run` `{1}`,
/// the access `{0,3,4}` — the access **is** the member's.
const INTERSECTION_UNKNOWN: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box & unknown { return new Box(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `Box & Other` where `Other` is a readable body **without** the member: the
/// intersection still carries `Box.run`. Reference: ``/``/` → {0,2,3}`.
const INTERSECTION_OTHER_NO_RUN: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  other(): number { return 2; }\n}\nfunction make(): Box & Other { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `Box & Other` where both readable bodies carry the member: the access belongs
/// to both sets. Reference: `Box.run` `{0,3,4}`, `Other.run` `{1,3}`, the access
/// `{0,1,3,4}`.
const INTERSECTION_BOTH: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box & Other { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// The cross-file shape: the member's own body lives in `lib.ets` and the
/// denied annotation `Box & Missing` in `page.ets`. Reference:
/// `lib.ets#0 → {lib#0, page#2}`, the access `page#1 → NO_RENAME_INFO`, and
/// `page#2 → {lib#0, page#2}`.
const INTERSECTION_CROSS_LIB: &str = "export class Box {\n  run(): number { return 1; }\n}\n";
const INTERSECTION_CROSS_PAGE: &str = "import { Box } from './lib';\nfunction make(): Box & Missing { return new Box(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// **`R0-MEMBER-UNREADABLE-ANNOTATION-OVER-REJECT`**, the unreadable-constituent
/// shape: an intersection constituent the reader cannot resolve to a type body
/// must be read **before** the verdict, and an **absorbing** one (`any`, an
/// unresolved name the program's error type makes `any`) leaves the whole
/// intersection without the member — the reference excludes `make().run()` from
/// every set.
///
/// The dangerous shortcut is to answer "same as the member" on the **first**
/// constituent that is the member's own body, before reading the rest: that
/// answers `{0,3,4}` and rewrites the denied access. This pin states the
/// reference's answer and the never-rewrite invariant directly.
#[test]
fn an_unreadable_intersection_constituent_never_rewrites_the_denied_access() {
    // Occurrences of `run`: `` the member, `` Other's same-named member,
    // `` the shield parameter, `` the denied `make.run`, `` `b.run`.
    for (label, text) in [
        ("Box & any", INTERSECTION_ANY),
        ("Box & Missing", INTERSECTION_MISSING),
        ("Box & Other & Missing", INTERSECTION_THREE_MISSING),
    ] {
        assert_eq!(
            pairs_from(text, 0),
            Some(pairs(&[0, 4])),
            "`{label}`: the member's caret answers its declaration and `b.run()`, never the denied access"
        );
        assert_eq!(
            pairs_from(text, 1),
            Some(pairs(&[1])),
            "`{label}`: Other's same-named member answers its own declaration alone"
        );
        assert_eq!(
            pairs_from(text, 4),
            Some(pairs(&[0, 4])),
            "`{label}`: the `b.run()` caret answers the member's set"
        );
        assert_access_caret_refuses(text, 3);
        let (applied, _) = applied_pairs(text, 0);
        assert_eq!(
            applied,
            text.replace(
                "run(): number { return 1; }",
                "renamed(): number { return 1; }"
            )
            .replace("b.run();", "b.renamed();"),
            "`{label}`: the applied text keeps `make().run()` verbatim and rewrites only `b.run()`"
        );
    }
}

/// The same defect **across files**: the unreadable constituent of an imported
/// body's intersection must not make `lib.ets`'s member prove the access
/// `page.ets` denies.
#[test]
fn an_unreadable_intersection_constituent_across_files_never_rewrites_the_denied_access() {
    let files = [
        ("lib.ets", INTERSECTION_CROSS_LIB),
        ("page.ets", INTERSECTION_CROSS_PAGE),
    ];
    let project = project_of(&files);
    let member_set = pairs_multi(&[("lib.ets", 0), ("page.ets", 2)]);
    assert_eq!(
        pairs_at(&project, "lib.ets", &files, 0),
        Some(member_set.clone()),
        "`lib.ets`'s member answers its declaration and `page.ets`'s `b.run()`, \
         never the denied `make().run()`"
    );
    assert_eq!(
        pairs_at(&project, "page.ets", &files, 2),
        Some(member_set.clone()),
        "and `b.run()`'s caret answers the same set"
    );
    assert_eq!(
        pairs_at(&project, "page.ets", &files, 0),
        Some(pairs_multi(&[("page.ets", 0)])),
        "the shield parameter keeps its own rename"
    );
    assert_caret_refuses_at(&project, "page.ets", &files, 1);
    assert_eq!(
        applied_at(&project, "lib.ets", "lib.ets", &files, 0),
        INTERSECTION_CROSS_LIB.replace(
            "run(): number { return 1; }",
            "renamed(): number { return 1; }"
        ),
        "the applied `lib.ets` renames the declaration"
    );
    assert_eq!(
        applied_at(&project, "lib.ets", "page.ets", &files, 0),
        INTERSECTION_CROSS_PAGE.replace("b.run();", "b.renamed();"),
        "and the applied `page.ets` keeps `make().run()` verbatim"
    );
}

/// The contrast shapes the contract must **not** lose: `unknown` is the
/// intersection's identity (`T & unknown = T`), a readable constituent without
/// the member is neutral, and two readable carriers both keep the access.
///
/// The **access caret** of an intersection is not asserted here: the
/// receiver-resolution path (`R0-MEMBER-RECEIVER-UNION-CARET`) over-rejects it,
/// which is outside this file's contract. The refusal is pinned explicitly so
/// the registered miss cannot silently become a partial edit.
#[test]
fn a_neutral_or_readable_intersection_keeps_the_member() {
    // `Box & unknown` — occurrences `` member, `` Other's member, ``
    // shield, `` access, `` `b.run`.
    assert_eq!(
        pairs_from(INTERSECTION_UNKNOWN, 0),
        Some(pairs(&[0, 3, 4])),
        "`Box & unknown`: the access is the member's"
    );
    assert_eq!(
        pairs_from(INTERSECTION_UNKNOWN, 1),
        Some(pairs(&[1])),
        "`Box & unknown`: Other's same-named member is not the access's"
    );
    assert_eq!(
        pairs_from(INTERSECTION_UNKNOWN, 4),
        Some(pairs(&[0, 3, 4])),
        "`Box & unknown`: from `b.run()`"
    );
    assert_access_caret_refuses(INTERSECTION_UNKNOWN, 3);
    let (applied, _) = applied_pairs(INTERSECTION_UNKNOWN, 0);
    assert_eq!(
        applied,
        INTERSECTION_UNKNOWN
            .replace(
                "class Box {\n  run(): number { return 1; }\n}",
                "class Box {\n  renamed(): number { return 1; }\n}"
            )
            .replace("make().run()", "make().renamed()")
            .replace("b.run();", "b.renamed();"),
        "`Box & unknown`: the applied text rewrites the access and `b.run()`, never Other's member"
    );

    // `Box & Other` with `Other` readable and without the member — occurrences
    // `` member, `` shield, `` access, `` `b.run`.
    assert_eq!(
        pairs_from(INTERSECTION_OTHER_NO_RUN, 0),
        Some(pairs(&[0, 2, 3])),
        "a readable constituent without `run` leaves the access the member's"
    );
    assert_eq!(
        pairs_from(INTERSECTION_OTHER_NO_RUN, 3),
        Some(pairs(&[0, 2, 3])),
        "from `b.run()` as well"
    );
    assert_access_caret_refuses(INTERSECTION_OTHER_NO_RUN, 2);
    let (applied, _) = applied_pairs(INTERSECTION_OTHER_NO_RUN, 0);
    assert_eq!(
        applied,
        INTERSECTION_OTHER_NO_RUN
            .replace(
                "class Box {\n  run(): number { return 1; }\n}",
                "class Box {\n  renamed(): number { return 1; }\n}"
            )
            .replace("make().run()", "make().renamed()")
            .replace("b.run();", "b.renamed();"),
        "the readable neutral constituent keeps the access the member's"
    );

    // `Box & Other` with two readable carriers — occurrences ``/`` the two
    // members, `` shield, `` access, `` `b.run`.
    assert_eq!(
        pairs_from(INTERSECTION_BOTH, 0),
        Some(pairs(&[0, 3, 4])),
        "two carriers: Box's caret answers its declaration, the access and `b.run()`"
    );
    assert_eq!(
        pairs_from(INTERSECTION_BOTH, 1),
        Some(pairs(&[1, 3])),
        "and Other's caret answers its own declaration and the access"
    );
    assert_access_caret_refuses(INTERSECTION_BOTH, 3);
}

/// `function make<T>(x: T): Box & T` — a **type parameter** constituent is
/// opaque and cannot take `Box.run` away. Reference: ``/``/` → {0,2,3}`,
/// the shield ` → {1}`.
const INTERSECTION_TYPE_PARAM: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make<T>(x: T): Box & T { return new Box() as any; }\nfunction f(run: number) {\n  return make(1).run();\n}\nconst b = new Box();\nb.run();\n";

/// `type Alias = number` as an intersection constituent: the alias stands for a
/// neutral type. Reference ``/``/` → {0,2,3}`.
const INTERSECTION_ALIAS_NUMBER: &str = "class Box {\n  run(): number { return 1; }\n}\ntype Alias = number;\nfunction make(): Box & Alias { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `type Alias = Box[]` as a constituent: an array is neutral in an
/// intersection. Reference ``/``/` → {0,2,3}`.
const INTERSECTION_ALIAS_BOX_ARRAY: &str = "class Box {\n  run(): number { return 1; }\n}\ntype Alias = Box[];\nfunction make(): Box & Alias { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// `type Alias = Other` with `Other` carrying the member: exactly `Box & Other`.
/// Reference `Box.run` `{0,3,4}`, `Other.run` `{1,3}`, the access
/// `{0,1,3,4}`.
const INTERSECTION_ALIAS_OTHER: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\ntype Alias = Other;\nfunction make(): Box & Alias { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// An interface constitution without the member is neutral. Reference
/// ``/``/` → {0,2,3}`.
const INTERSECTION_SURFACE: &str = "class Box {\n  run(): number { return 1; }\n}\ninterface Surface {\n  area(): number;\n}\nfunction make(): Box & Surface { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// The neutral constituents that are **not** the `unknown` keyword: a type
/// parameter, an alias to a neutral type, an alias to an array, an alias to
/// another body and a readable interface without the member. All keep the
/// member — reading every constituent before the verdict must not drop them.
#[test]
fn a_neutral_constituent_that_is_not_the_keyword_keeps_the_member() {
    // `Box & T` — occurrences `` member, `` shield, `` access, `` `b.run`.
    assert_eq!(
        pairs_from(INTERSECTION_TYPE_PARAM, 0),
        Some(pairs(&[0, 2, 3])),
        "a type parameter constituent is opaque, so the member survives"
    );
    // The access caret is the registered `R0-MEMBER-RECEIVER-UNION-CARET` miss:
    // its own resolution refuses rather than answering; the member caret's
    // answer above is what this contract owns.
    assert_access_caret_refuses(INTERSECTION_TYPE_PARAM, 2);
    assert_eq!(
        pairs_from(INTERSECTION_TYPE_PARAM, 1),
        Some(pairs(&[1])),
        "the shield keeps its own rename"
    );

    // `type Alias = number`.
    assert_eq!(
        pairs_from(INTERSECTION_ALIAS_NUMBER, 0),
        Some(pairs(&[0, 2, 3])),
        "an alias to `number` is neutral"
    );

    // `type Alias = Box[]`.
    assert_eq!(
        pairs_from(INTERSECTION_ALIAS_BOX_ARRAY, 0),
        Some(pairs(&[0, 2, 3])),
        "an alias to an array of the body is neutral"
    );

    // `type Alias = Other`, both carrying — occurrences ``/`` the members,
    // `` shield, `` access, `` `b.run`.
    assert_eq!(
        pairs_from(INTERSECTION_ALIAS_OTHER, 0),
        Some(pairs(&[0, 3, 4])),
        "an alias to another carrier leaves the access in both members' sets"
    );
    assert_eq!(
        pairs_from(INTERSECTION_ALIAS_OTHER, 1),
        Some(pairs(&[1, 3])),
        "and Other's caret answers its declaration and the access"
    );

    // `Box & Surface`.
    assert_eq!(
        pairs_from(INTERSECTION_SURFACE, 0),
        Some(pairs(&[0, 2, 3])),
        "a readable interface without the member is neutral"
    );
}

/// `type Alias = any` as a constituent absorbs exactly like `& any`: the alias
/// must not be neutralized blindly. Reference: `Box.run` `{0,4}`, `Other.run`
/// `{1}`, the access `NO_RENAME_INFO`.
const INTERSECTION_ALIAS_ANY: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\ntype Alias = any;\nfunction make(): Box & Alias { return new Box() as any; }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// The alias is followed one step: an alias to an absorbing type still excludes
/// the denied access, and the applied text keeps it.
#[test]
fn an_alias_to_an_absorbing_type_still_excludes_the_access() {
    // Occurrences: `` member, `` Other's member, `` shield, `` access,
    // `` `b.run`.
    assert_eq!(
        pairs_from(INTERSECTION_ALIAS_ANY, 0),
        Some(pairs(&[0, 4])),
        "`type Alias = any`: the member answers its declaration and `b.run()`"
    );
    assert_eq!(
        pairs_from(INTERSECTION_ALIAS_ANY, 1),
        Some(pairs(&[1])),
        "`type Alias = any`: Other's member is not the access's"
    );
    assert_access_caret_refuses(INTERSECTION_ALIAS_ANY, 3);
    let (applied, _) = applied_pairs(INTERSECTION_ALIAS_ANY, 0);
    assert_eq!(
        applied,
        INTERSECTION_ALIAS_ANY
            .replace(
                "run(): number { return 1; }",
                "renamed(): number { return 1; }"
            )
            .replace("b.run();", "b.renamed();"),
        "`type Alias = any`: the applied text keeps `make().run()` verbatim"
    );
}

/// An intersection of `Box` with `annotation`, plus a readable `Other` without
/// the member, a shield parameter and an unrelated body. Occurrences of `run`:
/// `` the member, `` the shield, `` `make.run`, `` `b.run`.
fn intersected(annotation: &str) -> String {
    format!(
        "class Box {{\n  run(): number {{ return 1; }}\n}}\nclass Other {{\n  other(): number {{ return 2; }}\n}}\nfunction make(): {annotation} {{ return new Box() as any; }}\nfunction f(run: number) {{\n  return make().run();\n}}\nconst b = new Box();\nb.run();\n"
    )
}

/// The whole **neutral** list of bare builtin constituents, locked so the
/// classification cannot drift: the reference includes the access
/// (`// → {0,2,3}`) for every one of them.
#[test]
fn every_neutral_builtin_intersection_constituent_keeps_the_member() {
    for name in [
        "unknown", "object", "void", "number", "string", "boolean", "bigint", "symbol", "true",
        "false",
    ] {
        let text = intersected(&format!("Box & {name}"));
        assert_eq!(
            pairs_from(&text, 0),
            Some(pairs(&[0, 2, 3])),
            "`Box & {name}`: the access is the member's"
        );
        assert_eq!(
            pairs_from(&text, 3),
            Some(pairs(&[0, 2, 3])),
            "`Box & {name}`: from `b.run()` as well"
        );
        let (applied, _) = applied_pairs(&text, 0);
        assert!(
            applied.contains("make().renamed()"),
            "`Box & {name}`: the applied text rewrites the access: {applied}"
        );
    }
}

/// The whole **absorbing** list of bare constituents, locked: the reference
/// denies the access (`/ → {0,3}`, `` is `NO_RENAME_INFO`) for `any`,
/// `never`, `null`, `undefined` and a name the program does not resolve.
#[test]
fn every_absorbing_intersection_constituent_excludes_the_access() {
    for name in ["any", "never", "null", "undefined", "Missing"] {
        let text = intersected(&format!("Box & {name}"));
        assert_eq!(
            pairs_from(&text, 0),
            Some(pairs(&[0, 3])),
            "`Box & {name}`: the member answers its declaration and `b.run()`"
        );
        assert_access_caret_refuses(&text, 2);
        let (applied, _) = applied_pairs(&text, 0);
        assert!(
            applied.contains("make().run()"),
            "`Box & {name}`: the applied text keeps the denied access: {applied}"
        );
        assert!(
            applied.contains("b.renamed()"),
            "`Box & {name}`: and rewrites `b.run()`: {applied}"
        );
    }
}

// ------------------------------------------------- closed residual shapes

/// A nested class's **static** factory chain (`Box.make().run()`, where the
/// nested `Box.make(): Box` result is the nested body) answers the whole rename:
/// outer `{0,3}` / inner `{1,2}`.
#[test]
fn a_nested_static_factory_chain_answers_the_whole_rename() {
    assert_eq!(
        pairs_from(NESTED_STATIC_FACTORY, 0),
        Some(pairs(&[0, 3])),
        "the outer member answers its declaration and `outer.run()`"
    );
    assert_eq!(
        pairs_from(NESTED_STATIC_FACTORY, 1),
        Some(pairs(&[1, 2])),
        "and the nested member answers its declaration and its static-factory access"
    );
}

/// A nested conditional construction (`new (c ? (d ? A : B) : C)()`) and a
/// conditional-type result annotation (`boolean extends true ? A : B`) are read
/// through to the constituent each branch names. The reference answers `A.run`
/// `{0,3}`, `B.run` `{1}`, `C.run` `{2}` for the nested conditional, and
/// `B.run` `{1,2}` for `boolean extends true ? A : B` (pinned separately by
/// [`a_conditional_type_annotation_answers_its_else_arm`]). The nested ternary
/// used to be a registered residual; the id is gone and this pin now holds the
/// answer it used to refuse.
///
/// Classification pin for the nested conditional group: the inner
/// `(d ? A : B)` group is a conditional's branch, never an arrow parameter
/// list. The outer conditional's `:` follows that group's `)`, and a `:` alone
/// no longer marks the group as a return-type annotation, so no phantom
/// function-body scope opens and the constituent the branch names is not
/// shadowed. The narrower shape — a branch that is itself a valid parameter
/// list while a `=>` still follows later in the statement — is tracked by.
#[test]
fn a_nested_ternary_construction_reads_the_branch_it_names() {
    assert_eq!(
        pairs_from(TERNARY_NESTED, 0),
        Some(pairs(&[0, 3])),
        "the nested conditional's first constituent answers the access"
    );
    assert_eq!(
        pairs_from(TERNARY_NESTED, 3),
        Some(pairs(&[0, 3])),
        "from the access caret too"
    );
}

/// A conditional-type result annotation
/// (`type R = boolean extends true ? A : B; function make(): R`) produces its
/// **else** arm, so `A.run`'s caret answers its declaration alone and `B.run`'s
/// caret answers B's declaration and the access. This is the same value-producing
/// type the occurrence scan's verdict reads, so caret and scan agree on the
/// else arm.
#[test]
fn a_conditional_type_annotation_answers_its_else_arm() {
    assert_eq!(
        pairs_from(CONDITIONAL_TYPE, 0),
        Some(pairs(&[0])),
        "the false branch of `boolean extends true ? A : B` is B, not the member"
    );
    assert_eq!(
        pairs_from(CONDITIONAL_TYPE, 1),
        Some(pairs(&[1, 2])),
        "so B's caret answers the access"
    );
}
