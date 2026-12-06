//! `R0-MEMBER-ASYNC-DECLARATION-RESULT`: a function-like **declaration**'s
//! `async` modifier is part of its result identity, so an un-`await`ed call
//! result never binds a member access to the declared inner return type's body.
//!
//! # The defect these pins guard
//!
//! `function make(): Box { … }` hands out a `Box`, so `make().run()` is
//! `Box.run`. An `async function make(): Box { … }` hands out a
//! `Promise<Box>`: the access is `Promise.run` — no such member — and neither
//! the written annotation (`Box`) nor the body's `return new Box()` is the
//! call's type. The readers that decide the *precise* result identity
//! ([`Navigation::declaration_result_type_body_identity`] and its
//! `annotated_result_type_bodies` / `call_result_shape_verdict` twins) read
//! only the written annotation or the body's `return`, so they proved `Box`
//! and bound the access to `Box.run` — a wrong rename/definition target.
//!
//! The fix records the modifier **once** in the shared declaration-result
//! reader ([`crate::analysis::receiver`], which widened from `async`
//! to every wrapper ArkTS spells) and lets both the written-annotation entry
//! ([`function_result_annotation`], [`function_result_type_start`]) and the
//! inferred-`return` entry ([`Navigation::declaration_result_type_body_identity`])
//! consume it. This layer models no promise/`await` wrapper, so every async
//! declaration result **fails closed** rather than approximating the wrapper
//! away.
//!
//! # Scope: one conclusion, every axis
//!
//! The contract of this issue is the **precise identity** axis, whose consumers
//! are `definition`, `references`, `rename` and `prepareRename` — all four read
//! the same [`Navigation`] proof. `hover` and `completion` answer through
//! **separate, pre-existing approximations** (hover's same-file lexical name
//! fallback, completion's `analysis/sdk_surface` expression projection) that
//! disagreed with the identity axis for every un-modelled wrapper
//! (`Promise<Box>`, `Box[]`) and disagreed with *each other* for an annotated
//! `async` declaration. This issue added **no** async branch to either;
//! [`hover_and_completion_agree_with_the_navigation_axis_about_a_wrapper`] used
//! to pin their answers so the change could not silently widen.
//!
//!  then closed the general gap the narrowing left open: the wrapper
//! conclusion moved into one shared reader ([`crate::analysis::receiver`]) that
//! all three axes consume, and the pin above now asserts the **converged**
//! result instead. This file still owns the `async` **declaration** shapes it
//! introduced; the full wrapper matrix — `Promise<T>`, `T[]`, tuples, the
//! cross-file importer — is
//! [`member_wrapper_receiver_identity`](member_wrapper_receiver_identity.rs).
//!
//! # Reference behavior
//!
//! The four identity consumers are asserted together on every shape — the
//! denied access answers `definition = None`, `references = {}`,
//! `prepareRename = None` and `rename = Ok(None)`, never a partial
//! `WorkspaceEdit` — and the non-async controls resolve the member as before.
//!
//! An object-literal method result reaches the declaration reader on the same
//! path a class method's does since: the binder binds the literal's
//! method as the declarator's `SymbolKind::Function` child
//! (`R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`), so the **non-async** spelling
//! resolves the member on every axis and only the `async` spelling stays
//! refused. This suite pins the `async` refusal — identity, hover and
//! completion together — and `member_wrapper_receiver_identity` owns the
//! non-async contrast. The modifier recognition behind both is also covered by
//! the pure `type_syntax` unit tests.
//!
//! Coverage per the repository test contract: success (the non-async function,
//! method and cross-file factory resolve), boundary (annotated and unannotated
//! async results, a class method, an object-literal method, a cross-file
//! importer), failure (the denied access answers nothing and the member's own
//! rename leaves no partial edit) and cleanup (pure hermetic fixtures, no
//! external SDK, editor or device).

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
            config_digest: "member-async-declaration-result".to_string(),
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

/// The declaration `definition` answers at `needle#occurrence` of `rel`, as its
/// start position, or `None` when the caret names no declaration.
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

/// The `(file, occurrence)` set `references` answers at `needle#occurrence` of
/// `rel`, declaration included.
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

/// The rename outcome at `needle#occurrence` of `rel`, as the answered
/// `(file, occurrence)` set, `Ok(None)` for a caret that answers no rename, or
/// the refusal.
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

/// Whether `prepareRename` advertises the caret at `needle#occurrence` of `rel`.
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

/// The hover body at `needle#occurrence` of `rel`, or `None`.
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

/// The completion labels at `needle#occurrence` of `rel`.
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

/// The `(file, occurrence)` set of an expected answer.
fn pairs(entries: &[(&str, usize)]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = entries
        .iter()
        .map(|(name, occurrence)| ((*name).to_string(), *occurrence))
        .collect();
    pairs.sort();
    pairs
}

/// The byte offset of a UTF-16 LSP position in `source` (the production
/// `LineIndex`'s conversion, kept local so the fixture columns cannot drift).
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

/// `async function make(): Box`, the **written-annotation** result path.
/// Occurrences of `run`: `` the member declaration, `` the access the
/// declaration denies (`make.run`), `` the typed access (`box.run`).
const ASYNC_ANNOTATED: &str = "class Box {\n  run(): void {}\n}\nasync function make(): Box {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The same without a return annotation, the **inferred-`return`** result path.
/// Occurrences as above.
const ASYNC_INFERRED: &str = "class Box {\n  run(): void {}\n}\nasync function make() {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// An **`async` class method**: `f.make()` reaches the member's declaration
/// through the receiver value's type body. Occurrences as above.
const ASYNC_METHOD: &str = "class Box {\n  run(): void {}\n}\nclass Factory {\n  async make(): Box {\n    return new Box();\n  }\n}\nconst f = new Factory();\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// An **`async` object-literal method**. Occurrences as above.
const ASYNC_OBJECT_METHOD: &str = "class Box {\n  run(): void {}\n}\nconst f = {\n  async make(): Box {\n    return new Box();\n  }\n};\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The non-async control of [`ASYNC_ANNOTATED`], same occurrences.
const SYNC_FUNCTION: &str = "class Box {\n  run(): void {}\n}\nfunction make(): Box {\n  return new Box();\n}\nconst a = make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// The non-async control of [`ASYNC_METHOD`], same occurrences.
const SYNC_METHOD: &str = "class Box {\n  run(): void {}\n}\nclass Factory {\n  make(): Box {\n    return new Box();\n  }\n}\nconst f = new Factory();\nconst a = f.make().run();\nconst box: Box = new Box();\nconst b = box.run();\n";

/// An `async` factory a **cross-file importer** calls. Occurrences of `run` in
/// the page: `` the denied access.
const CROSS_ASYNC_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport async function make(): Box {\n  return new Box();\n}\n";
const CROSS_ASYNC_PAGE: &str = "import { make } from './lib';\nconst a = make().run();\n";

/// The non-async spelling of the cross-file factory.
const CROSS_SYNC_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport function make(): Box {\n  return new Box();\n}\n";
const CROSS_SYNC_PAGE: &str = "import { make } from './lib';\nconst a = make().run();\n";

// ------------------------------------------------------------------------- pins

/// **`R0-MEMBER-ASYNC-DECLARATION-RESULT`**, the written-annotation path: an
/// `async function make(): Box` result is a `Promise<Box>`, so the denied
/// `make().run()` carries no member identity.
///
/// The four navigation-identity consumers are asserted together: `definition`
/// answers nothing, `references` is empty, `prepareRename` advertises nothing
/// and `rename` answers `Ok(None)` — never a partial edit. The member's **own**
/// declaration rename leaves no partial edit either: because a same-named
/// access cannot be resolved to the body, the whole member rename refuses
/// ([`RenameError::IncompleteProject`]) instead of dropping the token and
/// producing stale code.
#[test]
fn an_async_annotated_declaration_result_fails_closed() {
    let project = one_file(ASYNC_ANNOTATED);
    let files = [("lib.ets", ASYNC_ANNOTATED)];

    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "the denied `make().run()` names no declaration"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 1),
        Vec::new(),
        "and it is no reference of the member"
    );
    assert!(
        !prepared(&project, "lib.ets", &files, "run", 1),
        "the access caret advertises no rename"
    );
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(None),
        "and answers no rename"
    );

    // The member's own caret still proves what it can: the declaration and the
    // typed access are the member's references — the denied access is excluded.
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "the member's references exclude the denied access"
    );
    assert!(
        matches!(
            rename_outcome(&project, "lib.ets", &files, "run", 0),
            Err(RenameError::IncompleteProject(_))
        ),
        "the member rename refuses rather than leaving `make().run()` stale"
    );

    // The typed access **is** the member's, and `definition`/`references` say
    // so. `rename` still refuses the whole member: the denied access is
    // *unprovable* (not provably different), and `first_unprovable_member_use`
    // may not drop a token it cannot place without risking stale code.
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 2),
        Some(range_of(ASYNC_ANNOTATED, "run", 0).start),
        "the typed `box.run()` defines the member"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 2),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "and its references are the declaration and itself — the denied access is excluded"
    );
    assert!(
        !prepared(&project, "lib.ets", &files, "run", 2),
        "but the member's rename is refused while the denied access stays unprovable"
    );
    assert!(
        matches!(
            rename_outcome(&project, "lib.ets", &files, "run", 2),
            Err(RenameError::IncompleteProject(_))
        ),
        "so no partial edit is produced from the typed access either"
    );
}

/// **`R0-MEMBER-ASYNC-DECLARATION-RESULT`**, the inferred-`return` path: the
/// unannotated `async function make() { return new Box(); }` result is a
/// promise, so the body's `return` must not prove the call's type either.
///
/// Reading the `return` here is exactly the bypass the shared async property
/// closes: the written-annotation axis already refused the annotated spelling,
/// and a fix that only gated that axis would let this shape through.
#[test]
fn an_async_unannotated_declaration_result_fails_closed() {
    let project = one_file(ASYNC_INFERRED);
    let files = [("lib.ets", ASYNC_INFERRED)];

    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "the inferred async result names no declaration"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 1),
        Vec::new(),
        "and it is no member reference"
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
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "the member's references still exclude the denied access"
    );
    assert!(
        matches!(
            rename_outcome(&project, "lib.ets", &files, "run", 0),
            Err(RenameError::IncompleteProject(_))
        ),
        "and the member rename leaves no partial edit"
    );
}

/// **`R0-MEMBER-ASYNC-DECLARATION-RESULT`**: an **`async` class method** reaches
/// the same declaration-result reader through the receiver's type body, so
/// `f.make().run()` fails closed exactly like the top-level function.
#[test]
fn an_async_class_method_result_fails_closed() {
    let project = one_file(ASYNC_METHOD);
    let files = [("lib.ets", ASYNC_METHOD)];

    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "`f.make().run()` names no declaration"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 1),
        Vec::new(),
        "and it is no member reference"
    );
    assert!(!prepared(&project, "lib.ets", &files, "run", 1));
    assert_eq!(
        rename_outcome(&project, "lib.ets", &files, "run", 1),
        Ok(None)
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "the member's references exclude the denied access"
    );
    assert!(
        matches!(
            rename_outcome(&project, "lib.ets", &files, "run", 0),
            Err(RenameError::IncompleteProject(_))
        ),
        "and the member rename refuses rather than leaving it stale"
    );
}

/// **`R0-MEMBER-ASYNC-DECLARATION-RESULT`**: an `async` **object-literal
/// method** result is refused by **every** axis, hover and completion included.
///
/// The shape is the one closed: before it, the binder emitted no
/// symbol for the literal's `make`, so `hover`'s in-file token channel had no
/// candidate and its same-file **name fallback** answered `Box.run` for a
/// receiver every other axis refused — the last remaining contradiction of the
///  convergence. Binding the method as the declarator's `Function` child
/// ([`crate::analysis::scope`]) gives that channel the declaration, so the
/// shared `analysis::receiver` conclusion applies on hover too, and
/// `sdk_surface`'s expression projection refuses the wrapped result for
/// `completion` on the same path.
///
/// The non-async spelling of this shape is the contrast and is pinned where it
/// belongs, in `member_wrapper_receiver_identity`
/// (`a_plain_object_literal_method_answers_on_every_axis`): it answers the
/// member on all six axes.
#[test]
fn an_async_object_literal_method_result_fails_closed() {
    let text = ASYNC_OBJECT_METHOD;
    let project = one_file(text);
    let files = [("lib.ets", text)];
    assert_eq!(
        definition_at(&project, "lib.ets", &files, "run", 1),
        None,
        "the object-literal async result names no declaration"
    );
    assert_eq!(
        reference_pairs(&project, "lib.ets", &files, "run", 1),
        Vec::new(),
        "and it is no member reference"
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
    // The two declaration-driven axes: hover no longer answers through its
    // name fallback, and completion lists no member of the inner body.
    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
        "hover refuses the wrapped result instead of falling back to `Box.run`"
    );
    assert!(
        completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and completion lists no member of the inner body"
    );
    // The refusal is scoped to the wrapped access: the `Box`-typed receiver on
    // the very same file still answers on both axes, so the pin cannot pass by
    // breaking hover and completion everywhere.
    assert!(
        hover_at(&project, "lib.ets", &files, "run", 2).is_some(),
        "hover still describes the typed `box.run()`"
    );
    assert_eq!(
        completion_labels(&project, "lib.ets", &files, "run", 2),
        vec!["run".to_string()],
        "and completion still lists that member"
    );
}

/// The non-async controls: a top-level function and a class method still bind
/// `make().run()` to the member, and all four consumers agree on the `{0,1,2}`
/// set. This is the shape the async gate must not touch.
#[test]
fn a_non_async_declaration_result_keeps_its_member_identity() {
    for (label, text) in [("function", SYNC_FUNCTION), ("method", SYNC_METHOD)] {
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
            "`{label}`: and every spelling is a reference"
        );
        assert!(
            prepared(&project, "lib.ets", &files, "run", 1),
            "`{label}`: and the access caret advertises a rename"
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
    }
}

/// **`R0-MEMBER-ASYNC-DECLARATION-RESULT`**, the cross-file boundary: an
/// importer that calls an `async` exported factory gets no member identity,
/// while the non-async control still resolves the member in the declaring file.
#[test]
fn an_async_declaration_result_fails_closed_across_files() {
    let project = project_of(&[("lib.ets", CROSS_ASYNC_LIB), ("page.ets", CROSS_ASYNC_PAGE)]);
    let files = [("lib.ets", CROSS_ASYNC_LIB), ("page.ets", CROSS_ASYNC_PAGE)];
    assert_eq!(
        definition_at(&project, "page.ets", &files, "run", 0),
        None,
        "the importer's `make().run()` names no declaration"
    );
    assert_eq!(
        reference_pairs(&project, "page.ets", &files, "run", 0),
        Vec::new(),
        "and it is no member reference"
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

    let control = project_of(&[("lib.ets", CROSS_SYNC_LIB), ("page.ets", CROSS_SYNC_PAGE)]);
    let control_files = [("lib.ets", CROSS_SYNC_LIB), ("page.ets", CROSS_SYNC_PAGE)];
    assert_eq!(
        definition_at(&control, "page.ets", &control_files, "run", 0),
        Some(range_of(CROSS_SYNC_LIB, "run", 0).start),
        "the non-async control still resolves the member across files"
    );
}

/// **`R0-MEMBER-ASYNC-DECLARATION-RESULT`**, the `hover`/`completion` half this
/// issue could not own and did: a direct call to an `async`
/// declaration hands out a `Promise` wrapper, so the inner type body's members
/// are **not** the call result's members on **any** axis.
///
/// When this suite was written it pinned the opposite — hover answering through
/// its same-file lexical name fallback and completion answering through the
/// declaration-driven projection — because neither consumed the navigation
/// identity this issue proves, and each approximated the wrapper away on its
/// own. moved the wrapper conclusion into one shared reader
/// (`analysis::receiver`), which this file's two consumers now reach:
///
/// * `completion` projects the callee's rendered signature, whose
///   `result` field the declaring module decided once, and lists no member of the
///   wrapped result;
/// * `hover` asks that same conclusion
///   (`SdkSurface::expression_wraps_its_result`) before its name-keyed fallback
///   answers, so `run` is not described as `Box.run` for a `Promise<Box>`.
///
/// The two assertions below are the **converged** result: every axis answers
/// "no member of `Box`" for the denied access, and the typed access on the very
/// same file still resolves on all of them.
#[test]
fn hover_and_completion_agree_with_the_navigation_axis_about_a_wrapper() {
    let project = one_file(ASYNC_ANNOTATED);
    let files = [("lib.ets", ASYNC_ANNOTATED)];
    assert!(
        hover_at(&project, "lib.ets", &files, "run", 1).is_none(),
        "hover no longer describes the inner `run` at the denied access"
    );
    assert!(
        completion_labels(&project, "lib.ets", &files, "run", 1).is_empty(),
        "and completion no longer lists it"
    );

    // The unannotated spelling reaches the same answer as the annotated one —
    // the two approximations this file used to disagree with each other on now
    // read one conclusion.
    let inferred = one_file(ASYNC_INFERRED);
    let inferred_files = [("lib.ets", ASYNC_INFERRED)];
    assert!(
        hover_at(&inferred, "lib.ets", &inferred_files, "run", 1).is_none(),
        "hover answers nothing for the unannotated async shape either"
    );
    assert!(
        completion_labels(&inferred, "lib.ets", &inferred_files, "run", 1).is_empty(),
        "while completion still answers nothing for it"
    );

    // The fail-closed answer is scoped to the wrapped receiver: the typed access
    // on the same file keeps its member on both axes.
    assert!(
        hover_at(&project, "lib.ets", &files, "run", 2).is_some_and(|value| value.contains("run")),
        "hover still describes the typed `box.run()`"
    );
    assert_eq!(
        completion_labels(&project, "lib.ets", &files, "run", 2),
        vec!["run".to_string()],
        "and completion still lists it"
    );
}
