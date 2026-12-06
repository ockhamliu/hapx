//! `R0-MEMBER-WRAPPER-RECEIVER-IDENTITY`: `hover`, `completion` and the
//! navigation identity axis read **one** conclusion about a call's receiver.
//!
//! # The defect these pins guard
//!
//! `function make(): Box` hands out a `Box`, so `make().run()` is `Box.run`. But
//! `async function make(): Box` hands out a `Promise<Box>`, `function make():
//! Promise<Box>` hands out the promise, and `function make(): Box[]` hands out an
//! array: in every one of those the members reachable through the receiver are
//! the **wrapper's** own, never `Box`'s.
//!
//! Three axes each decided that for themselves and therefore contradicted one
//! another on the same `make().run()`:
//!
//! * the navigation identity axis (`definition`, `references`, `rename`,
//!   `prepareRename`, from ) failed closed;
//! * `hover`'s **same-file lexical, name-keyed** fallback found any in-file
//!   `Box.run` and described it, receiver be damned;
//! * `completion`'s declaration-driven projection advanced on the callee's
//!   **written** return annotation and listed `Box`'s members.
//!
//! # The one conclusion
//!
//! The answer now lives in [`crate::analysis::receiver`], a token-only reader
//! above `syntax`: given a function-like declaration's **name** token it decides
//! whether a direct call hands out that declaration's own type or a **wrapper**
//! (`async`, an explicit `Promise<T>`, a `T[]`/tuple annotation). It is read
//! **once**, in the module that spells the declaration:
//!
//! * the navigation family asks it directly, before its written-annotation and
//!   inferred-`return` readers;
//! * the declaration-driven surface carries it on the rendered signature
//!   ([`SurfaceSignature::result`]) and refuses to project a wrapped result's
//!   members, which is what `completion` consumes;
//! * `hover` asks it before its name-keyed fallback answers a **member**
//!   position — through the surface when the receiver projects, and through the
//!   anchor file's own tokens when the *receiver* is what cannot be resolved.
//!
//! # Which declaration decides
//!
//! The token route has to name the declaration the call **reaches** before it can
//! read anything off it, and a file may spell the same name twice: an
//! `AsyncFactory { async make() }` beside a `PlainFactory { make() }`. Taking the
//! first of those is not a tie-break, it is a wrong answer — it makes `hover`
//! refuse an ordinary `f.make()` on `new PlainFactory()` while `definition`,
//! `references`, `rename` and `prepareRename` prove `Box.run` there. The rule
//! ([`crate::analysis::receiver::callee_result`]) therefore narrows the
//! candidates to the receiver's **own type body** and then requires **one**
//! survivor; a call it cannot pin leaves the consumer refusing nothing, because a
//! read that failed must never become a wrapper conclusion. The four pins below
//! named `a_same_name_…` / `a_single_…` / `an_ambiguous_…` are the two ends of
//! that rule: a wrapped declaration that must **not** decide, and a wrapped
//! declaration that still must.
//!
//! No feature carries an `async` branch of its own, and no wrapper is modelled
//! further than "refuse it": this suite models no `await`, no generic
//! `Promise` substitution and no element access, exactly as the issue's
//! non-goals require.
//!
//! # Coverage
//!
//! Per the repository test contract, in batches:
//!
//! * **success / contrast** — a plain `function make(): Box`, a `Box` variable
//!   receiver, a non-async **object-literal method** receiver and the
//!   `async`/`Promise<T>`/`Box[]` refusals of that same receiver shape;
//! * **boundary** — every wrapper family on every declaration shape ArkTS spells
//!   it: an annotated and an unannotated `async` function, an `async` class
//!   method, an explicit `Promise<T>`, a `T[]` and a tuple annotation, and a
//!   cross-file importer whose callee wraps in another file;
//! * **failure** — a wrapped receiver names no member on any axis, and the
//!   member's own declaration keeps its identity;
//! * **cleanup** — pure hermetic fixtures: a temporary project, an **empty** SDK
//!   model, no external SDK, editor or device.
//!
//! # The object-literal receiver
//!
//! The object-literal method receiver **converged** here: the binder binds the
//! literal's method as the declaring declarator's `SymbolKind::Function` child
//! (`crate::analysis::scope`), so hover's in-file token channel sees the
//! declaration, `analysis::sdk_surface` reads the same member, and the
//! navigation identity axis reads the literal's key — every axis now reaches the
//! shared `analysis::receiver` conclusion. `an_async_object_literal_method_reaches_hover_only_through_the_binder`
//! is the pin that **fails** if that binding is removed: it is the one shape
//! whose refusal can come only from the binder's candidate set.
//!
//! Two limits stay, and both are pinned rather than hidden: a literal the
//! initializer merely **contains** (`foo({ … })`, `({ … })`, a conditional
//! branch, an array element) is not the declarator's value, so no axis gains an
//! answer for it (`a_contained_object_literal_is_not_the_declarator_value`); and
//! `completion` reads a member's **written** annotation, so an inferred result
//! lists no member on the object-literal method and the class method alike.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{RenameError, prepare_rename, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

use arkts_lsp_test_support::answers::file_text;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;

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
            config_digest: "member-wrapper-receiver-identity".to_string(),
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

// ---------------------------------------------------------------------- answers

fn definition_at(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Option<lsp_types::Position> {
    definition(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
    )
    .map(|location| location.range.start)
}

fn reference_pairs(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Vec<(String, usize)> {
    let locations = references(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
        true,
    );
    let mut pairs: Vec<(String, usize)> = locations
        .iter()
        .map(|location| {
            let name = location
                .uri
                .as_str()
                .rsplit('/')
                .next()
                .expect("a file name")
                .to_string();
            let text = file_text(files, &name);
            let offset = byte_offset(text, location.range.start);
            let index = (0..text.matches(needle).count())
                .find(|index| offset_of(text, needle, *index) == offset)
                .unwrap_or_else(|| {
                    panic!("a reference at {offset} of {name} is no `{needle}` occurrence")
                });
            (name, index)
        })
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

fn prepared(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> bool {
    prepare_rename(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
    )
    .is_some()
}

fn rename_outcome(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Result<Option<Vec<(String, usize)>>, RenameError> {
    let answer = rename(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
        NEW_NAME,
    )?;
    let Some(edit) = answer else {
        return Ok(None);
    };
    let mut pairs: Vec<(String, usize)> = Vec::new();
    for (uri, edits) in edit.changes.expect("changes are keyed per document") {
        let name = uri
            .as_str()
            .rsplit('/')
            .next()
            .expect("a file name")
            .to_string();
        let text = file_text(files, &name);
        for edit in edits {
            let offset = byte_offset(text, edit.range.start);
            let index = (0..text.matches(needle).count())
                .find(|index| offset_of(text, needle, *index) == offset)
                .unwrap_or_else(|| {
                    panic!("an edit at {offset} of {name} is no `{needle}` occurrence")
                });
            pairs.push((name.clone(), index));
        }
    }
    pairs.sort();
    pairs.dedup();
    Ok(Some(pairs))
}

fn hover_at(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Option<String> {
    let hover = hover(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
    )?;
    Some(match hover.contents {
        lsp_types::HoverContents::Scalar(lsp_types::MarkedString::String(value)) => value,
        other => format!("{other:?}"),
    })
}

fn completion_labels(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Vec<String> {
    completion(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
    )
    .into_iter()
    .map(|item| item.filter_text.unwrap_or(item.label))
    .collect()
}

fn pairs(entries: &[(&str, usize)]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = entries
        .iter()
        .map(|(name, occurrence)| ((*name).to_string(), *occurrence))
        .collect();
    pairs.sort();
    pairs
}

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

// ---------------------------------------------------------------------- fixtures

/// The `Box` every one-file fixture declares, and the **two accesses** each
/// fixture ends with, in this order:
///
/// * `` — `const a = make.run;`, the **call-result** access under test;
/// * `` — `const b = box.run;`, the **typed** receiver that must keep
///   answering on the very same file.
///
/// (`` is always the member declaration.) A factory is spliced in between the
/// `Box` and the two accesses, so a fixture's occurrence numbering never shifts
/// with the shape of the factory under test.
const ACCESSES: &str =
    "const a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// One file with `factory` as the `make` declaration, in the order above.
fn fixture(factory: &str) -> String {
    format!("class Box {{\n  run(): void {{}}\n}}\n{factory}{ACCESSES}")
}

/// The **contrast**: a plain declaration whose call hands out its own type.
const PLAIN_FUNCTION: &str = "class Box {\n  run(): void {}\n}\nfunction make(): Box {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The `async` **written-annotation** path.
const ASYNC_ANNOTATED: &str = "class Box {\n  run(): void {}\n}\nasync function make(): Box {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The `async` **inferred-`return`** path: no annotation at all, so the wrapper
/// comes from the modifier alone.
const ASYNC_INFERRED: &str = "class Box {\n  run(): void {}\n}\nasync function make() {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// An explicit **`Promise<T>`** annotation on a plain declaration.
const PROMISE_FUNCTION: &str = "class Box {\n  run(): void {}\n}\nfunction make(): Promise<Box> {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// A **`T[]`** annotation.
const ARRAY_FUNCTION: &str = "class Box {\n  run(): void {}\n}\nfunction make(): Box[] {\n  return [];\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// A **tuple** annotation — the other sequence spelling.
const TUPLE_FUNCTION: &str = "class Box {\n  run(): void {}\n}\nfunction make(): [Box, string] {\n  return [new Box(), 'x'];\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// An `async` **class method**: the receiver is a value this layer cannot type
/// (`const f = new Factory()` carries no annotation), so the conclusion is
/// reached through the anchor file's own tokens rather than the projection.
/// Occurrences of `run` as above.
const ASYNC_METHOD: &str = "class Box {\n  run(): void {}\n}\nclass Factory {\n  async make(): Box {\n    return new Box();\n  }\n}\nconst f = new Factory();\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// A **cross-file importer** whose callee wraps in another module: the conclusion
/// has to travel on the rendered signature, because the callee's tokens are not
/// in the importer at all. Occurrences of `run` in the page: `` the wrapped
/// access, `` the non-wrapped sibling.
const CROSS_WRAP_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport async function make(): Box {\n  return new Box();\n}\nexport function plain(): Box {\n  return new Box();\n}\n";
const CROSS_WRAP_PAGE: &str =
    "import { make, plain } from './lib';\nconst a = make().run();\nconst b = plain().run();\n";

/// The **bare typed receiver**: no factory at all, so the file is only the
/// `Box` and its variable receiver. Occurrences of `run`: `` the declaration,
/// `` the access.
const TYPED_RECEIVER: &str =
    "class Box {\n  run(): void {}\n}\nconst box: Box = new Box();\nconst b = box.run();\n";

/// **The reviewer's P1 shape**: the wrapped `make` is declared **first** and the
/// plain one second, and the receiver reaches the **plain** declaration. A token
/// fallback that takes the first same-name `Function` symbol reads the `async`
/// one and denies a receiver that wraps nothing.
/// Occurrences of `run`: `` the member declaration, `` the access.
const SAME_NAME_PLAIN_RECEIVER: &str = "class Box {\n  run(): void {}\n}\nclass AsyncFactory {\n  async make(): Box {\n    return new Box();\n  }\n}\nclass PlainFactory {\n  make(): Box {\n    return new Box();\n  }\n}\nconst f = new PlainFactory();\nconst a = f.make().run();\n";

/// **The mirror of the P1 shape**: the plain `make` is declared first, the
/// wrapped one second, and the receiver reaches the **wrapped** declaration, so
/// the same same-name ambiguity must not become a reason to answer. Occurrences
/// of `run`: `` the member declaration, `` the access.
const SAME_NAME_WRAPPED_RECEIVER: &str = "class Box {\n  run(): void {}\n}\nclass PlainFactory {\n  make(): Box {\n    return new Box();\n  }\n}\nclass AsyncFactory {\n  async make(): Box {\n    return new Box();\n  }\n}\nconst f = new AsyncFactory();\nconst a = f.make().run();\n";

/// **The unambiguous wrapped case exists for**: one function-like `make`,
/// and the receiver an untyped value the anchor file's own tokens can only tie
/// to the declaration by its name. Occurrences of `run`: `` the member
/// declaration, `` the access.
const UNAMBIGUOUS_WRAPPED_RECEIVER: &str = "class Box {\n  run(): void {}\n}\nclass AsyncFactory {\n  async make(): Box {\n    return new Box();\n  }\n}\nfunction newFactory(): AsyncFactory {\n  return new AsyncFactory();\n}\nconst f = newFactory();\nconst a = f.make().run();\n";

/// Every wrapper family, one fixture per family so a regression names the shape
/// it broke: the `async` modifier annotated and inferred, an explicit
/// `Promise<T>`, both sequence spellings, the method form, and a generator — the
/// one `async` spelling whose `*` sits between the modifier and the name.
fn wrapped_fixtures() -> Vec<(&'static str, String)> {
    vec![
        ("async annotated", ASYNC_ANNOTATED.to_string()),
        ("async inferred", ASYNC_INFERRED.to_string()),
        ("Promise<Box>", PROMISE_FUNCTION.to_string()),
        ("Box[]", ARRAY_FUNCTION.to_string()),
        ("[Box, string]", TUPLE_FUNCTION.to_string()),
        ("async class method", ASYNC_METHOD.to_string()),
        (
            "async generator",
            fixture("async function* make(): Box {\n  yield new Box();\n}\n"),
        ),
        (
            "exported async",
            fixture("export async function make(): Box {\n  return new Box();\n}\n"),
        ),
    ]
}

// ------------------------------------------------------------------------- pins

/// **Acceptance criterion 2, success/contrast**: the shapes that hand out their
/// own type still answer **members on all three axes**.
///
/// A plain `function make(): Box` resolves `Box.run` through the call *and*
/// through the navigation identity proof, and a `Box`-typed variable receiver
/// resolves it in the declaration-driven projection. These are the rows the
/// shared conclusion must not touch, so they are asserted together rather than
/// one at a time: a change that made `hover` (or `completion`) refuse a receiver
/// it has always answered fails here.
#[test]
fn a_plain_result_keeps_its_member_on_every_axis() {
    let project = one_file(PLAIN_FUNCTION);
    let files = [("lib.ets", PLAIN_FUNCTION)];

    // The navigation identity axis.
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        Some(range_of(PLAIN_FUNCTION, "run", 0).start),
        "`make().run()` defines `Box.run`"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]),
        "and it is a reference of the member"
    );
    assert!(
        prepared(&project, "lib.ets", &files, "run", 1),
        "the call-result access advertises a rename"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(Some(pairs(&[
            ("lib.ets", 0),
            ("lib.ets", 1),
            ("lib.ets", 2)
        ]))),
        "and the edit set is the declaration and both accesses"
    );

    // `hover` — the name-keyed fallback still answers, because nothing wraps.
    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_some_and(|value| value.contains("run")),
        "hover still describes `Box.run` at the call-result access"
    );
    // `completion` — the projection still projects the declared return type.
    assert_eq!(
        completion_labels(&project, "lib.ets", &files, "run", 1),
        vec!["run".to_string()],
        "and completion still lists the member after `make().`"
    );
}

/// **Acceptance criterion 2, the `Box` variable receiver**: a receiver that is
/// already a `Box` — no call, no wrapper — keeps its member on both
/// declaration-driven axes. This is the contrast that tells a wrapper refusal
/// apart from "hover stopped answering members".
#[test]
fn a_typed_variable_receiver_keeps_its_member_on_hover_and_completion() {
    let project = one_file(TYPED_RECEIVER);
    let files = [("lib.ets", TYPED_RECEIVER)];
    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_some(),
        "hover describes `box.run()` on the typed receiver"
    );
    assert_eq!(
        completion_labels(&project, "lib.ets", &files, "run", 1),
        vec!["run".to_string()],
        "and completion lists the member after `box.`"
    );
}

/// **Acceptance criterion 1, failure**: every wrapper family is refused by
/// **every** axis, asserted together so no axis can drift back on its own.
///
/// For each shape this pins the whole table at once: `hover` describes no
/// member of the inner type body, `completion` lists none of them, and the four
/// navigation-identity consumers refuse the access — `definition = None`,
/// `references = {}`, `prepareRename = None`, `rename = Ok(None)`, never a
/// partial edit.
#[test]
fn a_wrapped_result_names_no_member_of_the_inner_body_on_any_axis() {
    for (label, text) in wrapped_fixtures() {
        let project = one_file(&text);
        let files = [("lib.ets", text.as_str())];

        assert!(
            hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
            "`{label}`: hover describes no member of the inner type body"
        );
        assert!(
            completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
            "`{label}`: and completion lists none of them"
        );
        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 1),
            None,
            "`{label}`: definition agrees — the access names no declaration"
        );
        assert!(
            reference_pairs(&project, "lib.ets", &files, "run", 1).is_empty(),
            "`{label}`: and it is no reference of the inner member"
        );
        assert!(
            !prepared(&project, "lib.ets", &files, "run", 1),
            "`{label}`: no rename is advertised at the access"
        );
        assert_eq!(
            rename_outcome(&project, "lib.ets", &files, "run", 1),
            Ok(None),
            "`{label}`: and no rename is answered"
        );
    }
}

/// **The refusal is scoped to the wrapped receiver**: the very same file still
/// answers `Box.run` on the `Box`-typed variable receiver, on both axes. Without
/// this the previous test would also pass if the shared conclusion simply broke
/// `hover` and `completion` everywhere.
#[test]
fn a_wrapped_factory_leaves_the_typed_receiver_on_the_same_file_answering() {
    for (label, text) in wrapped_fixtures() {
        let project = one_file(&text);
        let files = [("lib.ets", text.as_str())];
        assert!(
            hover_at(&project, "lib.ets", &files, "run", 2).is_some(),
            "`{label}`: hover still describes the typed `box.run()`"
        );
        assert_eq!(
            completion_labels(&project, "lib.ets", &files, "run", 2),
            vec!["run".to_string()],
            "`{label}`: and completion still lists that member"
        );
        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 2),
            Some(range_of(&text, "run", 0).start),
            "`{label}`: the navigation axis still proves it too"
        );
    }
}

/// **Acceptance criterion 1, the cross-file boundary**: the conclusion is read
/// once, in the module that spells the declaration, and travels on the rendered
/// signature — so an importer whose callee wraps in **another file** is refused
/// exactly like a same-file one, while its non-wrapped sibling still resolves.
///
/// A same-file token reader could not answer this case at all (the callee's
/// tokens are not in the importer), which is what makes it the boundary the
/// shared carrier has to hold.
#[test]
fn a_cross_file_wrapped_result_agrees_with_its_non_wrapped_sibling() {
    let project = project_of(&[("lib.ets", CROSS_WRAP_LIB), ("page.ets", CROSS_WRAP_PAGE)]);
    let files = [("lib.ets", CROSS_WRAP_LIB), ("page.ets", CROSS_WRAP_PAGE)];

    // The wrapped callee: refused on all six answers.
    assert!(
        hover_at(&project, "page.ets", &files, "run", 0).is_none(),
        "hover describes no member of `Box` through the imported `Promise<Box>`"
    );
    assert!(
        completion_labels(&project, "page.ets", &files, "run", 0).is_empty(),
        "and completion lists none of them"
    );
    assert_eq!(
        definition_at(&project, "page.ets", &files, "run", 0),
        None,
        "definition agrees"
    );
    assert!(
        reference_pairs(&project, "page.ets", &files, "run", 0).is_empty(),
        "and the access is no reference of the member"
    );
    assert!(
        !prepared(&project, "page.ets", &files, "run", 0),
        "no rename is advertised"
    );
    assert_eq!(
        rename_outcome(&project, "page.ets", &files, "run", 0),
        Ok(None),
        "and none is answered"
    );

    // The non-wrapped sibling, imported the same way: still the member's.
    assert_eq!(
        definition_at(&project, "page.ets", &files, "run", 1),
        Some(range_of(CROSS_WRAP_LIB, "run", 0).start),
        "the non-wrapped imported callee still resolves the member"
    );
    assert!(
        hover_at(&project, "page.ets", &files, "run", 1).is_some(),
        "hover still describes it there"
    );
}

/// **The member keeps its own identity**: refusing a wrapped receiver is scoped
/// to the *receiver*, so the declaration the wrapper hides behind still has
/// references, and renaming it from the declaration caret still edits what it
/// can prove. The renamed access is the typed one; the denied access is
/// unprovable rather than provably different, so the member rename refuses
/// whole (`RenameError::IncompleteProject`) instead of leaving `make().run()`
/// stale — the strategy established, which this issue does not change.
#[test]
fn a_wrapped_result_does_not_take_the_members_own_identity_with_it() {
    let project = one_file(ASYNC_ANNOTATED);
    let files = [("lib.ets", ASYNC_ANNOTATED)];
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 0),
        Some(range_of(ASYNC_ANNOTATED, "run", 0).start),
        "the member's own caret still defines it"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "its references are the declaration and the typed access — the denied one is excluded"
    );
    assert!(
        matches!(
            rename_outcome(&project, "lib.ets", &files, "run", 0),
            Err(RenameError::IncompleteProject(_))
        ),
        "and the member rename refuses rather than leaving the denied access stale"
    );
}

/// **, the regression pin**: a same-name declaration the call does
/// **not** reach must not refuse an ordinary receiver.
///
/// The wrapped `make` is declared first here, and the receiver reaches the
/// **plain** one. Reading the first same-name `Function` symbol answers `wrapped`
/// for a call whose result is a `Box` — `hover` says nothing while `definition`,
/// `references`, `rename` and `prepareRename` all prove `Box.run`. This is the
/// exact scenario from the review, asserted against the whole navigation axis so
/// the fix cannot make `hover` agree by accident.
///
/// Fails on the implementation under review: `hover` answers `None` there.
#[test]
fn a_same_name_wrapped_declaration_leaves_the_plain_receiver_answering() {
    let project = one_file(SAME_NAME_PLAIN_RECEIVER);
    let files = [("lib.ets", SAME_NAME_PLAIN_RECEIVER)];

    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_some_and(|value| value.contains("run")),
        "hover describes `Box.run`: the receiver reaches the plain `make`, not the async one"
    );
    // The axis this gate exists to agree with: the navigation identity proof
    // resolves the very same access, so `hover` answering nothing is the
    // contradiction removes, not a refusal both axes share.
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        Some(range_of(SAME_NAME_PLAIN_RECEIVER, "run", 0).start),
        "definition resolves `Box.run` through the plain receiver"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
        "and the access is a reference of that member"
    );
    assert!(
        prepared(&project, "lib.ets", &files, "run", 1),
        "the access advertises a rename"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(Some(pairs(&[("lib.ets", 0), ("lib.ets", 1)]))),
        "and renaming it edits the declaration and the access"
    );
}

/// **, the mirror**: the same same-name ambiguity must not become a
/// reason to *answer*.
///
/// The plain `make` is declared first, the wrapped one second, and the receiver
/// reaches the **async** declaration — the shape where failing open would
/// reintroduce 's own contradiction (`hover` names `Box.run` through a
/// `Promise<Box>` while every other axis refuses). All six answers are asserted
/// together, so no axis can drift back on its own.
#[test]
fn a_same_name_plain_declaration_leaves_the_wrapped_receiver_refused() {
    let project = one_file(SAME_NAME_WRAPPED_RECEIVER);
    let files = [("lib.ets", SAME_NAME_WRAPPED_RECEIVER)];

    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
        "hover describes no member of the inner type body through the async receiver"
    );
    assert!(
        completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and completion lists none of them"
    );
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "definition agrees — the access names no declaration"
    );
    assert!(
        reference_pairs(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and it is no reference of the inner member"
    );
    assert!(
        !prepared(&project, "lib.ets", &files, "run", 1),
        "no rename is advertised at the access"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(None),
        "and no rename is answered"
    );
}

/// **The unambiguous single candidate still fails closed** — 's original
/// behaviour, which the same-name rule must not cost.
///
/// One function-like `make` in the file, and a receiver this anchor file's own
/// tokens cannot tie to a class body from the spelling alone: it comes from a
/// **factory call** (`const f = newFactory()`), so the disambiguation has to
/// follow the initializer's written result. A fix that answered whenever the
/// tokens were unsure would answer here, and this row is what says it may not.
#[test]
fn a_single_wrapped_candidate_still_refuses_the_receiver() {
    let project = one_file(UNAMBIGUOUS_WRAPPED_RECEIVER);
    let files = [("lib.ets", UNAMBIGUOUS_WRAPPED_RECEIVER)];

    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
        "hover describes no member of the inner type body"
    );
    assert!(
        completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and completion lists none of them"
    );
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "definition agrees"
    );
    assert!(
        reference_pairs(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and it is no reference of the inner member"
    );
    assert!(
        !prepared(&project, "lib.ets", &files, "run", 1),
        "no rename is advertised"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(None),
        "and no rename is answered"
    );
}

/// **The disambiguation reaches through the receiver, not past it**: two
/// same-name declarations, and a receiver whose type is only reachable by
/// following the factory's *written* return annotation.
///
/// This is the row that separates "narrow to the receiver's own type body" from
/// "give up whenever the file spells the name twice". Without the hop the reader
/// would find two candidates, conclude nothing, and **fail open** — answering
/// `Box.run` for a call the navigation axis refuses, which is 's original
/// bug returning through the back door. It is the over-correction guard for the
/// uniqueness requirement, in the shape where the requirement would otherwise
/// be the wrong answer.
#[test]
fn an_ambiguous_name_behind_a_factory_receiver_still_fails_closed() {
    let text = "class Box {\n  run(): void {}\n}\nclass PlainFactory {\n  make(): Box {\n    return new Box();\n  }\n}\nclass AsyncFactory {\n  async make(): Box {\n    return new Box();\n  }\n}\nfunction newFactory(): AsyncFactory {\n  return new AsyncFactory();\n}\nconst f = newFactory();\nconst a = f.make().run();\n";
    let project = one_file(text);
    let files = [("lib.ets", text)];

    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
        "hover describes no member of the inner type body: the receiver is an AsyncFactory"
    );
    assert!(
        completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and completion lists none of them"
    );
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "definition agrees"
    );
    assert!(
        reference_pairs(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and it is no reference of the inner member"
    );
    assert!(
        !prepared(&project, "lib.ets", &files, "run", 1),
        "no rename is advertised"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(None),
        "and no rename is answered"
    );
}

// ------------------------------- object-literal method receivers

/// **`R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`**, the **annotated** spelling: a
/// non-async object-literal method whose written annotation names the result.
/// Occurrences of `run`: `` the member declaration, `` the access, `` the
/// typed receiver that must keep answering on the very same file.
const PLAIN_OBJECT_METHOD: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  make(): Box {\n    return new Box();\n  }\n};\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The same literal with the result **inferred** from the method body's
/// `return`. is what makes this spelling reach the identity axis:
/// the object-literal reader charged one expression hop more than the class
/// method's, so the navigation axis's `EXPRESSION_DEPTH` was spent a level early and the
/// inferred result failed closed. Occurrences as above.
const INFERRED_OBJECT_METHOD: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  make() {\n    return new Box();\n  }\n};\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The **class-method control** of [`INFERRED_OBJECT_METHOD`]: the same inferred
/// result on a class body, which has always resolved. Occurrences as above.
const INFERRED_CLASS_METHOD: &str = "class Box {\n  run(): void {}\n}\nclass Factory {\n  make() {\n    return new Box();\n  }\n}\nconst f = new Factory();\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// **, Shape B**: an object-literal property whose value is an
/// annotated arrow function (`make: (): Box => new Box()`). Occurrences of
/// `run`: `` the member declaration, `` the access `f.make.run`.
const ARROW_PROPERTY_VALUE: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  make: (): Box => new Box()\n};\nconst a = f.make().run();\n";

/// **, Shape B (inferred)**: an arrow property whose result is
/// inferred from the concise body. Occurrences as above.
const INFERRED_ARROW_PROPERTY_VALUE: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  make: () => new Box()\n};\nconst a = f.make().run();\n";

/// **, Shape A**: a nested object literal whose inner method returns
/// `Box`. The outer literal's property `a` holds the inner literal. Occurrences
/// of `run`: `` the member declaration, `` the access `f.a.make.run`.
const NESTED_LITERAL_METHOD: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  a: {\n    make(): Box {\n      return new Box();\n    }\n  }\n};\nconst a = f.a.make().run();\n";

/// **, Shape A (inferred)**: a nested literal whose inner method's
/// result is inferred from its body's `return`. Occurrences as above.
const INFERRED_NESTED_LITERAL_METHOD: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  a: {\n    make() {\n      return new Box();\n    }\n  }\n};\nconst a = f.a.make().run();\n";

/// The wrapper families an **object-literal method** can spell: the `async`
/// modifier, an explicit `Promise<Box>` and a `Box[]`. Occurrences as above.
fn wrapped_object_method_fixtures() -> Vec<(&'static str, String)> {
    vec![
        (
            "async object method",
            "class Box {\n  run(): void {}\n}\nconst f = {\n  async make(): Box {\n    return new Box();\n  }\n};\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n".to_string(),
        ),
        (
            "Promise<Box> object method",
            "class Box {\n  run(): void {}\n}\nconst f = {\n  make(): Promise<Box> {\n    return new Box();\n  }\n};\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n".to_string(),
        ),
        (
            "Box[] object method",
            "class Box {\n  run(): void {}\n}\nconst f = {\n  make(): Box[] {\n    return [];\n  }\n};\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n".to_string(),
        ),
    ]
}

/// **, acceptance criterion 1 (success/contrast)**: a **non-async**
/// object-literal method resolves the member on the navigation-identity axis and
/// on `hover`, and the **annotated** spelling resolves it on `completion` too.
///
/// The pin is the whole table at once, because the defect was a disagreement
/// between the axes: before the binder bound the literal's method
/// (`analysis::scope`) `completion` listed nothing for the annotated spelling,
/// and before the object-literal reader stopped over-charging the expression
/// bound the **inferred** spelling resolved on `hover` alone while the identity
/// axis refused. A change that breaks any one axis reddens here.
///
/// `completion` is asserted for the annotated spelling only: it reads a member's
/// **written** annotation, so a result inferred from a body `return` lists no
/// member — on this spelling and on the class method's alike, which
/// [`an_inferred_object_literal_method_answers_what_the_class_method_answers`]
/// states as an equality rather than leaving it to drift.
#[test]
fn a_plain_object_literal_method_answers_on_every_axis() {
    for (label, text, completion_expected) in [
        ("annotated", PLAIN_OBJECT_METHOD, true),
        ("inferred", INFERRED_OBJECT_METHOD, false),
    ] {
        let project = one_file(text);
        let files = [("lib.ets", text)];

        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 1),
            Some(range_of(text, "run", 0).start),
            "`{label}`: the access defines the member"
        );
        assert_eq!(
            reference_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]),
            "`{label}`: every spelling is a reference"
        );
        assert!(
            prepared(&project, "lib.ets", &files, "run", 1),
            "`{label}`: the access caret advertises a rename"
        );
        assert_eq!(
            rename_outcome(&project, "lib.ets", &files, "run", 1),
            Ok(Some(pairs(&[
                ("lib.ets", 0),
                ("lib.ets", 1),
                ("lib.ets", 2)
            ]))),
            "`{label}`: the edit set is the declaration and both accesses"
        );
        assert!(
            hover_at(&project, "lib.ets", &files, "run", 1)
                .is_some_and(|value| value.contains("run")),
            "`{label}`: hover describes the member at the access"
        );
        let completion = completion_labels(&project, "lib.ets", &files, "run", 1);
        assert_eq!(
            !completion.is_empty(),
            completion_expected,
            "`{label}`: completion lists the member exactly when the result is a written annotation"
        );
        if completion_expected {
            assert_eq!(completion, vec!["run".to_string()], "`{label}`: the member");
        }
    }
}

/// **, the class-method control**: the object-literal method's
/// inferred spelling answers **exactly** what the equivalent class method
/// answers — including the one axis the class path does not reach.
///
/// `completion` reads a member's **written** annotation
/// (`analysis/sdk_surface`), so a receiver whose result comes from a body
/// `return` lists no member — on the class method and on the object-literal
/// method alike. This pin states that equality rather than the object-literal
/// answer alone, so the two cannot drift apart, and it is the documented
/// limitation this change does not widen: asks the object-literal
/// path to reach the class path, not to overtake it.
#[test]
fn an_inferred_object_literal_method_answers_what_the_class_method_answers() {
    let object = one_file(INFERRED_OBJECT_METHOD);
    let object_files = [("lib.ets", INFERRED_OBJECT_METHOD)];
    let class = one_file(INFERRED_CLASS_METHOD);
    let class_files = [("lib.ets", INFERRED_CLASS_METHOD)];

    for (axis, object_answer, class_answer) in [
        (
            "definition",
            definition_at(&object, "lib.ets", &object_files, "run", 1).is_some(),
            definition_at(&class, "lib.ets", &class_files, "run", 1).is_some(),
        ),
        (
            "references",
            !reference_pairs(&object, "lib.ets", &object_files, "run", 1).is_empty(),
            !reference_pairs(&class, "lib.ets", &class_files, "run", 1).is_empty(),
        ),
        (
            "prepareRename",
            prepared(&object, "lib.ets", &object_files, "run", 1),
            prepared(&class, "lib.ets", &class_files, "run", 1),
        ),
        (
            "rename",
            rename_outcome(&object, "lib.ets", &object_files, "run", 1).is_ok(),
            rename_outcome(&class, "lib.ets", &class_files, "run", 1).is_ok(),
        ),
        (
            "hover",
            hover_at(&object, "lib.ets", &object_files, "run", 1).is_some(),
            hover_at(&class, "lib.ets", &class_files, "run", 1).is_some(),
        ),
        (
            "completion",
            !completion_labels(&object, "lib.ets", &object_files, "run", 1).is_empty(),
            !completion_labels(&class, "lib.ets", &class_files, "run", 1).is_empty(),
        ),
    ] {
        assert_eq!(
            object_answer, class_answer,
            "`{axis}`: the object-literal method answers what the class method answers"
        );
    }
    // The five resolved axes really do resolve (the equality above would also
    // hold if both refused everywhere).
    assert!(
        definition_at(&object, "lib.ets", &object_files, "run", 1).is_some()
            && !reference_pairs(&object, "lib.ets", &object_files, "run", 1).is_empty()
            && prepared(&object, "lib.ets", &object_files, "run", 1)
            && rename_outcome(&object, "lib.ets", &object_files, "run", 1).is_ok()
            && hover_at(&object, "lib.ets", &object_files, "run", 1).is_some(),
        "the inferred object-literal method resolves on the identity axis and hover"
    );
}

/// **, Shape B**: an object-literal property whose value is an arrow
/// function answers on the identity axis exactly what the equivalent method
/// shape answers — `definition`, `references`, `rename`, `prepareRename` and
/// `hover` all resolve; `completion` does not project through property values
/// yet (the `sdk_surface` member reader sees only method-shape children), so
/// neither the annotated nor the inferred spelling lists the member.
#[test]
fn an_arrow_property_value_answers_on_the_identity_axis() {
    for (label, text) in [
        ("annotated arrow", ARROW_PROPERTY_VALUE),
        ("inferred arrow", INFERRED_ARROW_PROPERTY_VALUE),
    ] {
        let project = one_file(text);
        let files = [("lib.ets", text)];

        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 1),
            Some(range_of(text, "run", 0).start),
            "`{label}`: the access defines the member"
        );
        assert_eq!(
            reference_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
            "`{label}`: every spelling is a reference"
        );
        assert!(
            prepared(&project, "lib.ets", &files, "run", 1),
            "`{label}`: the access caret advertises a rename"
        );
        assert_eq!(
            rename_outcome(&project, "lib.ets", &files, "run", 1),
            Ok(Some(pairs(&[("lib.ets", 0), ("lib.ets", 1)]))),
            "`{label}`: the edit set is the declaration and the access"
        );
        assert!(
            hover_at(&project, "lib.ets", &files, "run", 1)
                .is_some_and(|value| value.contains("run")),
            "`{label}`: hover describes the member at the access"
        );
    }
}

/// **, Shape A**: a nested object literal whose inner method returns
/// `Box` answers on the identity axis. The outer literal's property `a` holds
/// the inner literal; `f.a.make().run()` resolves `run` to `Box.run`.
#[test]
fn a_nested_object_literal_method_answers_on_the_identity_axis() {
    for (label, text) in [
        ("annotated nested", NESTED_LITERAL_METHOD),
        ("inferred nested", INFERRED_NESTED_LITERAL_METHOD),
    ] {
        let project = one_file(text);
        let files = [("lib.ets", text)];

        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 1),
            Some(range_of(text, "run", 0).start),
            "`{label}`: the access defines the member"
        );
        assert_eq!(
            reference_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
            "`{label}`: every spelling is a reference"
        );
        assert!(
            prepared(&project, "lib.ets", &files, "run", 1),
            "`{label}`: the access caret advertises a rename"
        );
        assert_eq!(
            rename_outcome(&project, "lib.ets", &files, "run", 1),
            Ok(Some(pairs(&[("lib.ets", 0), ("lib.ets", 1)]))),
            "`{label}`: the edit set is the declaration and the access"
        );
        assert!(
            hover_at(&project, "lib.ets", &files, "run", 1)
                .is_some_and(|value| value.contains("run")),
            "`{label}`: hover describes the member at the access"
        );
    }
}

/// **, acceptance criterion 1 (failure)**: an object-literal method
/// whose result is a **wrapper** is refused by **every** axis, asserted together
/// so no axis can drift back on its own — `hover` describes no member of the
/// inner body (its name fallback no longer bypasses the shared conclusion),
/// `completion` lists none, and the four identity consumers answer nothing.
#[test]
fn a_wrapped_object_literal_method_is_refused_on_every_axis() {
    for (label, text) in wrapped_object_method_fixtures() {
        let project = one_file(&text);
        let files = [("lib.ets", text.as_str())];

        assert!(
            hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
            "`{label}`: hover describes no member of the inner type body"
        );
        assert!(
            completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
            "`{label}`: and completion lists none of them"
        );
        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 1),
            None,
            "`{label}`: definition agrees"
        );
        assert!(
            reference_pairs(&project, "lib.ets", &files, "run", 1).is_empty(),
            "`{label}`: and it is no reference of the inner member"
        );
        assert!(
            !prepared(&project, "lib.ets", &files, "run", 1),
            "`{label}`: no rename is advertised"
        );
        assert_eq!(
            rename_outcome(&project, "lib.ets", &files, "run", 1),
            Ok(None),
            "`{label}`: and no rename is answered"
        );
    }
}

/// **, the refusal is scoped**: the very same file still answers the
/// `Box`-typed receiver on the declaration-driven axes, so the pin above cannot
/// pass by breaking hover and completion everywhere.
#[test]
fn a_wrapped_object_literal_method_leaves_the_typed_receiver_answering() {
    for (label, text) in wrapped_object_method_fixtures() {
        let project = one_file(&text);
        let files = [("lib.ets", text.as_str())];
        assert!(
            hover_at(&project, "lib.ets", &files, "run", 2).is_some(),
            "`{label}`: hover still describes the typed `box.run()`"
        );
        assert_eq!(
            completion_labels(&project, "lib.ets", &files, "run", 2),
            vec!["run".to_string()],
            "`{label}`: and completion still lists that member"
        );
        assert_eq!(
            definition_at(&project, "lib.ets", &files, "run", 2),
            Some(range_of(text.as_str(), "run", 0).start),
            "`{label}`: the navigation axis still proves it"
        );
    }
}

/// Definition can follow the imported class-valued factory's written result.
/// An imported object method with the same written result also resolves.
/// The async method returns a promise and cannot expose the inner member.
/// References and rename require a separately proven occurrence identity.
#[test]
fn imported_factory_definition_respects_the_return_type() {
    const CLASS_VALUE_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport class Factory {\n  make(): Box {\n    return new Box();\n  }\n}\nexport const f: Factory = new Factory();\n";
    const OBJECT_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport const f = {\n  make(): Box {\n    return new Box();\n  }\n};\n";
    const OBJECT_ASYNC_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport const f = {\n  async make(): Box {\n    return new Box();\n  }\n};\n";
    const PAGE: &str = "import { f } from './lib';\nconst a = f.make().run();\n";

    for (label, lib, definition_expected) in [
        ("class-valued import", CLASS_VALUE_LIB, true),
        ("object literal", OBJECT_LIB, true),
        ("async object literal", OBJECT_ASYNC_LIB, false),
    ] {
        let project = project_of(&[("lib.ets", lib), ("page.ets", PAGE)]);
        let files = [("lib.ets", lib), ("page.ets", PAGE)];
        assert!(
            hover_at(&project, "page.ets", &files, "run", 0).is_none(),
            "`{label}`: hover describes no member of the imported receiver"
        );
        assert!(
            completion_labels(&project, "page.ets", &files, "run", 0).is_empty(),
            "`{label}`: completion lists none"
        );
        assert_eq!(
            definition(
                &project.snapshot(),
                &project.uri("page.ets"),
                position_of(PAGE, "run", 0),
            ),
            definition_expected.then(|| lsp_types::Location {
                uri: project.uri("lib.ets").parse().expect("valid library URI"),
                range: range_of(lib, "run", 0),
            }),
            "`{label}`: definition follows only the proven member"
        );
        assert!(
            reference_pairs(&project, "page.ets", &files, "run", 0).is_empty(),
            "`{label}`: and it is no reference"
        );
        assert!(
            !prepared(&project, "page.ets", &files, "run", 0),
            "`{label}`: no rename is advertised"
        );
        assert_eq!(
            rename_outcome(&project, "page.ets", &files, "run", 0),
            Ok(None),
            "`{label}`: and none is answered"
        );
    }

    // The same-file literal still answers on every axis, so the refusal above is
    // the boundary's and not a blanket one.
    let project = one_file(PLAIN_OBJECT_METHOD);
    let files = [("lib.ets", PLAIN_OBJECT_METHOD)];
    assert!(
        definition_at(&project, "lib.ets", &files, "run", 1).is_some()
            && !completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "the same-file literal answers on the identity axis and completion"
    );
}

/// The literal a declarator's initializer merely **contains**, one fixture per
/// containment: a call argument, a parenthesized expression, an array element, a
/// trailing `as` assertion, and a conditional branch. Occurrences of `run`: ``
/// the member declaration, `` the access on the `unknown` receiver.
const CALL_ARGUMENT_LITERAL: &str = "class Box {\n  run(): void {}\n}\nconst x = foo({\n  make(): Box {\n    return new Box();\n  }\n});\nconst a = x.make().run();\n";
const PARENTHESIZED_LITERAL: &str = "class Box {\n  run(): void {}\n}\nconst x = ({\n  make(): Box {\n    return new Box();\n  }\n});\nconst a = x.make().run();\n";
const ARRAY_ELEMENT_LITERAL: &str = "class Box {\n  run(): void {}\n}\nconst x = [{\n  make(): Box {\n    return new Box();\n  }\n}];\nconst a = x.make().run();\n";
const ASSERTED_LITERAL: &str = "class Box {\n  run(): void {}\n}\nconst x = {\n  make(): Box {\n    return new Box();\n  }\n} as Shape;\nconst a = x.make().run();\n";
const CONDITIONAL_LITERAL: &str = "class Box {\n  run(): void {}\n}\nconst x = c ? {\n  make(): Box {\n    return new Box();\n  }\n} : {\n  make(): Box {\n    return new Box();\n  }\n};\nconst a = x.make().run();\n";

/// An `async` object-literal method reached through an **unprojectable alias**:
/// `const g = f` gives `g` no written annotation and no literal initializer, so
/// `analysis::sdk_surface` cannot project `g.make`. Occurrences of `run`: ``
/// the member declaration, `` the access.
const ALIASED_ASYNC_OBJECT_METHOD: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  async make(): Box {\n    return new Box();\n  }\n};\nconst g = f;\nconst a = g.make().run();\n";

/// The initializer's value determines which members are reachable. Grouping
/// preserves the literal's value and lets Definition find the result member.
/// A conditional with matching branches also supports occurrence identity.
#[test]
fn a_contained_object_literal_is_not_the_declarator_value() {
    for (label, text, definition_expected, identity_answers) in [
        ("call argument", CALL_ARGUMENT_LITERAL, false, false),
        ("parenthesized", PARENTHESIZED_LITERAL, true, false),
        ("array element", ARRAY_ELEMENT_LITERAL, false, false),
        ("trailing assertion", ASSERTED_LITERAL, false, false),
        ("conditional branch", CONDITIONAL_LITERAL, true, true),
    ] {
        let project = one_file(text);
        let files = [("lib.ets", text)];

        assert!(
            completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
            "`{label}`: completion lists no member of a receiver this layer cannot type"
        );
        assert!(
            hover_at(&project, "lib.ets", &files, "run", 1).is_some(),
            "`{label}`: hover's inference channel answers — on the base too, so this is no regression"
        );
        assert_eq!(
            definition(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(text, "run", 1),
            ),
            definition_expected.then(|| lsp_types::Location {
                uri: project.uri("lib.ets").parse().expect("valid library URI"),
                range: range_of(text, "run", 0),
            }),
            "`{label}`: definition follows only the proven member"
        );
        assert_eq!(
            reference_pairs(&project, "lib.ets", &files, "run", 1),
            if identity_answers {
                pairs(&[("lib.ets", 0), ("lib.ets", 1)])
            } else {
                Vec::new()
            },
            "`{label}`: references answer exactly what the base answered"
        );
        assert_eq!(
            prepared(&project, "lib.ets", &files, "run", 1),
            identity_answers,
            "`{label}`: prepareRename answers exactly what the base answered"
        );
        let expected_rename: Result<Option<Vec<(String, usize)>>, RenameError> = if identity_answers
        {
            Ok(Some(pairs(&[("lib.ets", 0), ("lib.ets", 1)])))
        } else {
            Ok(None)
        };
        assert_eq!(
            rename_outcome(&project, "lib.ets", &files, "run", 1),
            expected_rename,
            "`{label}`: rename answers exactly what the base answered"
        );
    }
}

/// ** review (P2, falsifiability)**: the one shape whose refusal can
/// come **only** from the binder's `SymbolKind::Function` candidates.
///
/// `const g = f` leaves `g` a value `analysis::sdk_surface` cannot project — no
/// written annotation, no literal initializer — so `expression_wraps_its_result`
/// is `false` and hover falls to the anchor file's tokens: the shared
/// `analysis::receiver::callee_result`, narrowed to the file's function-like
/// symbols named `make`. With the binder binding the literal's method
/// (`analysis::scope`) that candidate set holds exactly one declaration, its
/// `async` conclusion applies, and hover refuses; with the binding removed the
/// set is empty, `callee_result` answers `None` (fail-open by design), and the
/// same-file name fallback answers `Box.run` for a `Promise<Box>` receiver.
///
/// Measured: base `850e562` → `hover` answers; this branch → `hover` refuses.
/// Reverting only `crates/arkts/lsp/src/analysis/scope.rs` flips this assertion
/// back to answering, so it is the feature-level pin that makes the mechanism
/// narrative falsifiable rather than descriptive — the other object-literal
/// pins resolve through `sdk_surface` and do not constrain the binding.
#[test]
fn an_async_object_literal_method_reaches_hover_only_through_the_binder() {
    let text = ALIASED_ASYNC_OBJECT_METHOD;
    let project = one_file(text);
    let files = [("lib.ets", text)];

    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
        "hover refuses the aliased async result instead of falling back to `Box.run`"
    );
    assert!(
        completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "completion lists no member of the unprojectable receiver"
    );
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "definition answers nothing"
    );
    assert!(
        reference_pairs(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and it is no reference"
    );
    assert!(
        !prepared(&project, "lib.ets", &files, "run", 1),
        "no rename is advertised"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(None),
        "and none is answered"
    );
}
