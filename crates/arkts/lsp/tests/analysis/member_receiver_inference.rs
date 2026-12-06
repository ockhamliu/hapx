//! `R0-MEMBER-RECEIVER-TYPE-INFERENCE`: a member spelling is decided by the
//! **value or type its receiver provably produces**, read from the declarations
//! the file (and the modules it imports) spell — never by lexical coincidence,
//! and never by dropping a token the layer cannot place.
//!
//! # The defect these pins guard
//!
//! The receiver proof reads these shapes: `this` inside the member's own body or
//! a subclass of it, a name that resolves to the body (`new Box()`, `Box.m`), a
//! qualified name through a namespace alias, a name whose own declaration proves
//! its type (`b: Box`, `const b = new Box()`), a **call result**
//! (`make().run()`), a **member read of a value** (`this.held.run()`,
//! `h.box.run()`), a **construction under parentheses** (`(new Box()).run()`)
//! and a **subclass's `this`** (`class Sub extends Base`).
//!
//! Any other shape falls back to the declaring file's lexical rule, which
//! resolves the token with the file's own scopes. A same-named **parameter or
//! local** ("the shield") then takes it: the token silently leaves the edit set
//! and the rename answers a **partial** set with a stale spelling in it, so the
//! applied text is broken code. On the `SHIELDED` fixture below a rename from
//! `lib.ets (1,2)` would answer `lib.ets [(1,2), (8,2)]` and miss the access at
//! `(5,16)` — the parameter `run` claims it, so `make().run()` keeps the old
//! spelling while the declaration and `b.run()` change. The correct set is
//! `lib.ets [(1,2), (5,16), (8,2)]`.
//!
//! The same shape in an **importing** file refuses wholesale instead (the
//! fallback there is `Refuse`), which is the safe half of the same defect: the
//! reference answers these renames, so over-rejection is the expensive
//! direction.
//!
//! # Reference behavior
//!
//! Every expectation below is the DevEco-customized TypeScript answer, measured
//! with a read-only `ts.LanguageService` driver outside the repository (the
//! exact fixtures of this file, one program per case, `getScriptKind ->
//! ts.ScriptKind.ETS`/`TS`). `(file, occurrence-of-the-needle)` sets, one set
//! per caret (every caret of a shape answers the same set):
//!
//! ```text
//! ANNOTATED        {lib#0 (1,2), lib#1 (3,41), lib#2 (5,23), lib#3 (8,26)}
//! OPTIONAL_UNION   {lib#0..#6}   — `x?: Box`, `x: Box | null`, `x: Box |
//!                  undefined`, `this.a`, `this.b!`, `this.c` (the reference
//!                  reports TS18048/TS2532 on the unguarded ones and still
//!                  answers all seven)
//! FACTORY {lib#0, make, infer, alias}
//! FACTORY_CHAIN {lib#0, makeBox, makeHolder.box, h.box}
//! CONSTRUCTION Box.run {lib#0,,, } Inner.run {lib#1,, }
//!                  — the two bodies stay apart, `new NS.Inner()` included
//! SUBCLASS_THIS Base.run {lib#0, } Other.run {lib#2, }
//! SUBCLASS_IMPORT  Base.run {lib#0, lib#1, page#0, page#3}
//!                  Unrelated.run {page#1, page#2}
//! SHIELDED         member {lib#0, lib#2, lib#3}; the parameter {lib#1} —
//!                  `findRenameLocations` from the member's declaration caret
//!                  includes the shielded `make().run()`, and the parameter's
//!                  own caret answers the parameter alone (`kind=parameter`)
//! FACTORY_THIRD    {lib#0, page#0 make(), page#1 infer(), page#2 (make()),
//!                  page#3 new Box()} — the factory declared in a third module
//! OBJLIT_THIS      {lib#0, lib#1 arrow-in-literal}
//! UTF16            {lib#0, lib#1 (4,49), lib#2 (5,20)} — UTF-16 columns: the
//!                  emoji counts two units, the two CJK characters one each
//! DEEP_PARENS      {lib#0, lib#1 (3,28)} — `((((new Box())))).run()`
//! ```
//!
//! # The rule these pins lock
//!
//! A spelling is decided from a **readable source**: an annotation (`x: C`,
//! `x?: C`, `x!: C`, `x: C | null`), a construction (`new C()`, `(new C())`,
//! `new NS.C()`), a **factory's declared result** (a return annotation, or the
//! `return new C()` its own body spells — in this file, through an import
//! binding, or in a third module), a **member's own declared type**
//! (`this.held.run()`, `h.box.run()`, `makeHolder().box.run()`), or a
//! **heritage clause** that reaches the member's body (`this` in a subclass, in
//! the declaring file and in an importing file). Proved to be the member ⇒
//! rewritten; proved to be another body ⇒ excluded; not provable ⇒ the rename
//! **refuses**, and a **value-flow receiver** (a call result, a construction, a
//! member read of one) refuses even in the declaring file: no scope binds the
//! head of such a receiver, so the lexical rule's answer is a coin flip, and the
//! partial set it produces is exactly the destructive outcome these pins guard
//! against.
//!
//! # Deliberate divergences from the reference
//!
//! The two factory shapes that used to fail closed here are **resolved**
//!
//! * a factory written as a **function expression** (`const make = () =>
//!   new Box()`, `const make = function () { return new Box(); }`) — the
//!   callee's declarator **initializer** is now read for a result type
//!   (`R0-MEMBER-FACTORY-EXPRESSION`);
//! * a factory that is a **method of an object literal** (`const f = { make():
//!   Box { … } }; f.make().run()`) — the object literal's own key is read for a
//!   result type (`R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`).
//!
//! Both now answer the reference's set from the access caret; the fail-closed
//! arm still has subjects whose **body** spells no readable result
//! (`() => pick()` with `pick` unreadable), covered by
//! [`an_unprovable_factory_refuses_instead_of_dropping_the_spelling`].
//!
//! An object literal's own property (`{ run() {} }` + a caret on it) is a
//! `kind=property` symbol of its own (`R0-OBJECT-PROPERTY-SYMBOL`), so its key
//! and its proven accesses answer their own set instead of `None`.
//!
//! Coverage per the repository test contract: success (every readable source
//! shape, with the **applied text** spelled out), boundary (optional/union/
//! definite-assignment annotations, one- and two-step factory chains, redundant
//! parentheses, a namespace-qualified construction, a third-module factory, a
//! shield, UTF-16 columns, `.ets`/`.ts`/`.js`, open vs preloaded-closed, a
//! damaged factory), failure (the exact refusal message, never a partial
//! `WorkspaceEdit`) and contrast (a provably different body's same-named member
//! keeps its own set: `Other.run` in the subclass fixture, `Unrelated.run` on
//! the page).
//!
//! 's addition to the same rule is the far file that **spells the member and
//! proves nothing**: the candidate is the occurrence axis's existing
//! `member_spelling` / `receiver_proof` answer — the pair whose convergence with
//! the caret is this rule's own (`R0-MEMBER-PROOF-CONVERGENCE`) — so the rename
//! **refuses** instead of answering the declaring file alone while the access
//! caret answers `None` for the same token. The shapes the layer *can* prove (a
//! direct construction, the destructuring spelling, a re-export barrel) keep
//! their whole sets. The conservative cost is pinned too: an untyped receiver
//! and a cyclic alias in another file are refused rather than answered, both
//! measured **misses** against the reference that the R0 rule prefers over a
//! partial edit.
//!
//!  then **upgraded the declarator alias** out of that refusal: the page
//! aliases the declaring module's exported factory into a local before calling
//! it (`const f = makeHolder; f().box.run()`), and the type-body axis now
//! follows that alias hop, so both sides answer the reference's whole set
//! (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`). The alias that proves nothing stays
//! refused: a shadowing binding, an unbound generic result, and a declarator
//! chain past the expression budget each keep the shape-level refusal rather
//! than a declaring-file-only edit.
//!
//! Every expectation is an exact value — a `(file, occurrence)` set, an applied
//! text, a UTF-16 range, an error message — never a count, so which token is
//! edited is always asserted exactly.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{
    IncompleteProject, RenameError, prepare_rename, rename, rename_requires_complete_project,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

use arkts_lsp_test_support::answers::file_text;
use arkts_lsp_test_support::coords::offset_of;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;

const NEW_NAME: &str = "renamed";

// ---------------------------------------------------------------- the project

/// A hermetic temporary project: one `entry` module whose source root holds the
/// fixture files, and an [`AnalysisHost`] over it.
struct Project {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
    root: PathBuf,
}

impl Project {
    fn new(language: LanguageKind) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let project_root = temp.path().to_path_buf();
        let root = project_root.join(match language {
            LanguageKind::ArkTs => "entry/src/main/ets",
            LanguageKind::TypeScript => "entry/src/main/ts",
            other => panic!("the fixture table covers the two measured languages: {other:?}"),
        });
        std::fs::create_dir_all(&root).expect("the source root");
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: project_root.clone(),
            workspace_uri: path_to_uri(&project_root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: project_root.join("entry"),
                source_root: root.clone(),
                language,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "member-receiver-inference".to_string(),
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

    /// Write `name` to disk without opening it: a **closed** file.
    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).expect("write the fixture file");
    }

    /// Write `name` to disk and open it as a document.
    fn open(&mut self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::write(&path, text).expect("write the fixture file");
        self.host
            .open(Document::from_path(path_to_uri(&path), &path, 1, text));
    }

    /// The production preload, with a non-vacuous precondition: the fixture must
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

/// A fixture shape: the files to write, which of them are **open**, the language
/// mode, and whether the preload runs first (a complete table).
struct Shape<'a> {
    language: LanguageKind,
    files: &'a [(&'a str, &'a str)],
    open: &'a [&'a str],
    preload: bool,
}

impl Shape<'_> {
    fn build(&self) -> Project {
        let mut project = Project::new(self.language);
        for (name, text) in self.files {
            project.write(name, text);
        }
        for name in self.open {
            let (_, text) = self
                .files
                .iter()
                .find(|(candidate, _)| candidate == name)
                .expect("an open file is a fixture file");
            project.open(name, text);
        }
        if self.preload {
            project.preload();
        }
        project
    }
}

// ------------------------------------------------------------------ positions

// `offset_of`, `position_of` and `range_of` are the shared harness's
// implementations (see the imports above): the coordinate conversion is the
// production `LineIndex`'s, so a fixture that carries astral or CJK text before
// a token cannot drift away from what the server sees.

/// The byte offset of a UTF-16 LSP position in `source`.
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

// -------------------------------------------------------------------- answers

/// The rename answer from the caret on `needle#occurrence` of `rel`, unwrapped.
fn renamed(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> lsp_types::WorkspaceEdit {
    rename(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
        NEW_NAME,
    )
    .expect("the rename is not refused")
    .expect("the rename resolves")
}

/// The refusal of the rename from the caret on `needle#occurrence` of `rel`.
fn refused(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> RenameError {
    rename(
        &project.snapshot(),
        &project.uri(rel),
        position_of(file_text(files, rel), needle, occurrence),
        NEW_NAME,
    )
    .expect_err("the rename must refuse rather than answer a set")
}

/// Where every edit of `edit` lands, as `(file, occurrence)` pairs: the
/// occurrence is the whole-word index of `needle` in that file's text — exactly
/// the reference's vocabulary, so the two sets compare token by token.
fn edit_pairs(
    edit: &lsp_types::WorkspaceEdit,
    files: &[(&str, &str)],
    needle: &str,
) -> Vec<(String, usize)> {
    let mut pairs = Vec::new();
    for (uri, edits) in edit
        .changes
        .clone()
        .expect("changes are keyed per document")
    {
        let name = uri
            .as_str()
            .rsplit('/')
            .next()
            .expect("a file name")
            .to_string();
        let text = file_text(files, &name);
        for edit in edits {
            let offset = byte_offset(text, edit.range.start);
            let occurrence = (0..text.matches(needle).count())
                .find(|index| offset_of(text, needle, *index) == offset)
                .unwrap_or_else(|| {
                    panic!("the edit at {offset} of {name} is no {needle} occurrence")
                });
            pairs.push((name.clone(), occurrence));
        }
    }
    pairs.sort();
    pairs
}

/// The `(file, occurrence)` set the rename from `needle#occurrence` of `rel`
/// answers.
fn renamed_pairs(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Vec<(String, usize)> {
    edit_pairs(
        &renamed(project, rel, files, needle, occurrence),
        files,
        needle,
    )
}

/// The `(file, occurrence)` pairs of a shape, spelled the way the test data
/// reads: `("lib.ets", 0)`.
fn pairs(entries: &[(&str, usize)]) -> Vec<(String, usize)> {
    let mut pairs: Vec<(String, usize)> = entries
        .iter()
        .map(|(name, occurrence)| ((*name).to_string(), *occurrence))
        .collect();
    pairs.sort();
    pairs
}

/// Where every location of `locations` lands, as `(file, occurrence-of-needle)`
/// pairs — the cross-file twin of [`edit_pairs`], so a `definition` or
/// `references` answer is compared in the same vocabulary as a rename.
fn location_pairs(
    locations: &[lsp_types::Location],
    files: &[(&str, &str)],
    needle: &str,
) -> Vec<(String, usize)> {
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
            let occurrence = (0..text.matches(needle).count())
                .find(|index| offset_of(text, needle, *index) == offset)
                .unwrap_or_else(|| {
                    panic!("the location at {offset} of {name} is no {needle} occurrence")
                });
            (name, occurrence)
        })
        .collect();
    pairs.sort();
    pairs
}

/// `rel`'s text with every edit of the rename applied, right to left.
fn applied(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> String {
    let edit = renamed(project, rel, files, needle, occurrence);
    let text = file_text(files, rel);
    let uri = project.uri(rel);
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
    out
}

/// `target`'s text with every edit the rename from `rel`'s caret makes **in
/// `target`** applied, right to left: the cross-file twin of [`applied`].
fn applied_in(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
    target: &str,
) -> String {
    let edit = renamed(project, rel, files, needle, occurrence);
    let text = file_text(files, target);
    let uri = project.uri(target);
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
    out
}

/// The ranges a rename from the caret on `needle#occurrence` rewrites, ascending.
fn renamed_ranges(
    project: &Project,
    rel: &str,
    files: &[(&str, &str)],
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Range> {
    let uri = project.uri(rel);
    let mut ranges: Vec<lsp_types::Range> = renamed(project, rel, files, needle, occurrence)
        .changes
        .expect("changes")
        .remove(&uri.parse().expect("uri"))
        .unwrap_or_default()
        .into_iter()
        .map(|edit| edit.range)
        .collect();
    ranges.sort_by_key(|range| (range.start.line, range.start.character));
    ranges
}

/// Every fixture file is named for the language its project declares.
fn language_for(name: &str) -> LanguageKind {
    match name.rsplit_once('.').map(|(_, ext)| ext) {
        Some("ets") => LanguageKind::ArkTs,
        _ => LanguageKind::TypeScript,
    }
}

// -------------------------------------------------------------------- fixtures

const ANNOTATED: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction viaParameter(x: Box) { return x.run(); }\nconst field: Box = new Box();\nconst viaField = field.run();\nclass Holder {\n  held: Box = new Box();\n  go() { return this.held.run(); }\n}\n";

const ANNOTATED_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nfunction viaParameter(x: Box) { return x.renamed(); }\nconst field: Box = new Box();\nconst viaField = field.renamed();\nclass Holder {\n  held: Box = new Box();\n  go() { return this.held.renamed(); }\n}\n";

const OPTIONAL_UNION: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction opt(x?: Box) { return x.run(); }\nfunction uni(x: Box | null) { return x!.run(); }\nfunction undef(x: Box | undefined) { return x.run(); }\nclass Holder {\n  a?: Box;\n  b: Box | null = null;\n  c!: Box;\n  go() { return this.a.run() + this.b!.run() + this.c.run(); }\n}\n";

const OPTIONAL_UNION_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nfunction opt(x?: Box) { return x.renamed(); }\nfunction uni(x: Box | null) { return x!.renamed(); }\nfunction undef(x: Box | undefined) { return x.renamed(); }\nclass Holder {\n  a?: Box;\n  b: Box | null = null;\n  c!: Box;\n  go() { return this.a.renamed() + this.b!.renamed() + this.c.renamed(); }\n}\n";

const FACTORY: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nfunction infer() { return new Box(); }\nfunction alias(): Box { return make(); }\nconst a = make().run();\nconst b = infer().run();\nconst c = alias().run();\n";

const FACTORY_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nfunction infer() { return new Box(); }\nfunction alias(): Box { return make(); }\nconst a = make().renamed();\nconst b = infer().renamed();\nconst c = alias().renamed();\n";

const FACTORY_CHAIN: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nfunction makeBox(): Box { return new Box(); }\nfunction makeHolder(): Holder { return new Holder(); }\nconst h = makeHolder();\nconst a = makeBox().run();\nconst b = makeHolder().box.run();\nconst c = h.box.run();\n";

const CONSTRUCTION: &str = "class Box {\n  run(): number { return 1; }\n}\nexport namespace NS {\n  export class Inner {\n    run(): number { return 2; }\n  }\n}\nconst a = new Box().run();\nconst b = (new Box()).run();\nconst c = ((new Box())).run();\nconst d = new NS.Inner().run();\nconst e = (new NS.Inner()).run();\n";

const SUBCLASS_THIS: &str = "class Base {\n  run(): number { return 1; }\n}\nclass Sub extends Base {\n  go() { return this.run(); }\n}\nclass Other {\n  run(): number { return 2; }\n  go() { return this.run(); }\n}\n";

const LIB_BASE: &str = "export class Base {\n  run(): number { return 1; }\n}\nexport class Sub extends Base {\n  go() { return this.run(); }\n}\n";

const PAGE_SUBCLASS: &str = "import { Base } from './lib';\nclass Local extends Base {\n  go() { return this.run(); }\n}\nclass Unrelated {\n  run(): number { return 2; }\n  go() { return this.run(); }\n}\nconst b = new Base();\nb.run();\n";

const PAGE_SUBCLASS_APPLIED: &str = "import { Base } from './lib';\nclass Local extends Base {\n  go() { return this.renamed(); }\n}\nclass Unrelated {\n  run(): number { return 2; }\n  go() { return this.run(); }\n}\nconst b = new Base();\nb.renamed();\n";

const LIB_FACTORY: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport function make(): Box { return new Box(); }\n";

const PAGE_FACTORY: &str = "import { Box, make } from './lib';\nconst box: Box = new Box();\nbox.run();\nconst a = make().run();\n";

const SHIELDED: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

const SHIELDED_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nfunction f(run: number) {\n  return make().renamed();\n}\nconst b = new Box();\nb.renamed();\n";

const LIB_THIRD: &str = "export class Box {\n  run(): number { return 1; }\n}\n";

const FACTORY_THIRD: &str = "import { Box } from './lib';\nexport function make(): Box { return new Box(); }\nexport function infer() { return new Box(); }\n";

const PAGE_THIRD: &str = "import { make, infer } from './factory';\nimport { Box } from './lib';\nconst a = make().run();\nconst b = infer().run();\nconst c = (make()).run();\nconst d = new Box().run();\n";

const ARROW_FACTORY_SHIELDED: &str = "class Box {\n  run(): number { return 1; }\n}\nconst make = () => new Box();\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

const OBJECT_METHOD_FACTORY_SHIELDED: &str = "class Box {\n  run(): number { return 1; }\n}\nconst f = { make(): Box { return new Box(); } };\nfunction g(run: number) {\n  return f.make().run();\n}\nconst b = new Box();\nb.run();\n";

/// A factory whose result **no declaration spells**: the arrow hands out
/// `pick()` and `pick` is a number, so the access at line 6 stays undecidable
/// even after `R0-MEMBER-FACTORY-EXPRESSION` taught the axis to read a
/// function-expression factory's result. The same-named parameter is what a
/// lexical fallback would silently swallow.
const ARROW_FACTORY_UNREADABLE: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction pick(): number { return 1; }\nconst make = () => pick();\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// The arrow's parameter rename, applied: the access (and the member) keep their
/// spelling because the shape is no lexical binding.
const ARROW_FACTORY_UNREADABLE_PARAM_APPLIED: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction pick(): number { return 1; }\nconst make = () => pick();\nfunction f(renamed: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// The object-literal method counterpart of [`ARROW_FACTORY_UNREADABLE`]: the
/// method's own body returns a call whose result no declaration spells.
const OBJECT_METHOD_FACTORY_UNREADABLE: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction pick(): number { return 1; }\nconst f = { make() { return pick(); } };\nfunction g(run: number) {\n  return f.make().run();\n}\nconst b = new Box();\nb.run();\n";

/// The object-literal method's parameter rename, applied.
const OBJECT_METHOD_FACTORY_UNREADABLE_PARAM_APPLIED: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction pick(): number { return 1; }\nconst f = { make() { return pick(); } };\nfunction g(renamed: number) {\n  return f.make().run();\n}\nconst b = new Box();\nb.run();\n";

const OBJLIT_THIS: &str = "class Box {\n  run(): number { return 1; }\n  go() {\n    const o = { f: () => this.run() };\n    return o;\n  }\n}\n";

const UTF16: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nconst e = '\u{1F600}'; const c = '\u{4E2D}\u{6587}'; const a = make().run();\nconst b = new Box().run();\n";

const DEEP_PARENS: &str =
    "class Box {\n  run(): number { return 1; }\n}\nconst a = ((((new Box())))).run();\n";

const DAMAGED_FACTORY: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box { return new Box();\nconst a = make().run();\n";

/// A union result whose body returns the other constituent: the declared union,
/// not the body's `return`, is the value's type, so the access stays in the
/// member's set (reference `UNION_OTHER_RETURNS_OTHER`: `{0, 2}`).
const UNION_OTHER_RETURNS_OTHER: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box | Other { return new Other(); }\nconst a = make().run();\n";

const UNION_OTHER_RETURNS_OTHER_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box | Other { return new Other(); }\nconst a = make().renamed();\n";

/// A union result one of whose constituents declares **no** member of the name:
/// the union has no such property, so the access is not the member's (reference:
/// the declaration alone, and no rename at the access).
const UNION_OTHER_NO_RUN: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n}\nfunction make(): Box | Other { return new Other(); }\nconst a = make().run();\n";

/// A declared result this layer cannot read (`Box[]`) whose body returns the
/// member's own construction: the declared type is the value's type, so the
/// body's `return` must not prove the access (reference: the declaration alone,
/// no rename at the access).
const ARRAY_RESULT_BODY_RETURNS_BOX: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box[] { return new Box(); }\nconst a = make().run();\n";

const FACTORY_TS: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nfunction infer() { return new Box(); }\nconst a = make().run();\nconst b = infer().run();\nconst c = (make()).run();\n";

const FACTORY_JS: &str = "class Box {\n  run() { return 1; }\n}\nfunction make() { return new Box(); }\nconst a = make().run();\nconst b = new Box().run();\n";

// ------------------------------------------------- the widened receiver shapes

/// A declared result (`Box`) whose body returns a **different** body: the
/// annotation, not the body's `return`, is the value's type, so the access stays
/// in `Box.run`'s set even though `make` returns `Other`.
const ANNOTATION_CONTRADICTS_BODY: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box { return new Other(); }\nconst a = make().run();\n";

/// A union result whose body returns the member's **own** constituent: the
/// declared union still collapses onto every constituent, so the answer is the
/// same as when the body returns the other one.
const UNION_BODY_RETURNS_MEMBER: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box | Other { return new Box(); }\nconst a = make().run();\n";

/// A union result with a same-named parameter shield and an unrelated
/// construction: ``/`` the two member declarations, `` the shield, ``
/// the access, `` `b.run`.
const UNION_SHIELDED: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nfunction make(): Box | Other { return new Other(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// A three-constituent union, every constituent carrying the member: ``–``
/// the three declarations, `` the shield, `` the access, `` `b.run`.
const UNION_THREE: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nclass Third {\n  run(): number { return 3; }\n}\nfunction make(): Box | Other | Third { return new Box(); }\nfunction f(run: number) {\n  return make().run();\n}\nconst b = new Box();\nb.run();\n";

/// A union whose second constituent a **type parameter** names
/// (`make<T>(x: T): Box | T`): the axis cannot name every constituent body, so
/// the union cannot be carried and the access must refuse. Occurrences of `run`:
/// `` `Box.run`, `` the access.
const UNION_UNNAMEABLE_CONSTITUENT: &str = "class Box {\n  run(): void {}\n}\nfunction make<T>(x: T): Box | T { return new Box(); }\nconst a = make(1).run();\n";

/// A **cyclic alias** union: `type A = B | Box; type B = A`. The alias walk
/// cannot enumerate the bodies the union names, so the access must refuse.
/// Occurrences of `run`: `` `Box.run`, `` the access.
const UNION_ALIAS_CYCLE: &str = "class Box {\n  run(): void {}\n}\ntype A = B | Box;\ntype B = A;\nfunction make(): A { return new Box(); }\nconst x = make().run();\n";

/// A factory result stored in a const declarator under a same-named shield.
const VALUE_FLOW_CONST: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make(): Box { return new Box(); }\nfunction f(run: number) {\n  const b = make();\n  return b.run();\n}\n";

/// A subclass that declares no member of its own: its construction inherits the
/// base's member.
const INHERIT_NEARER: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Mid extends Box {\n}\nconst m = new Mid();\nm.run();\n";

/// A member read of an object literal's field holding the body.
const OBJLIT_FIELD_HOLDER: &str = "class Box {\n  run(): number { return 1; }\n}\nconst holder = { box: new Box() };\nconst a = holder.box.run();\n";

/// `this` in a **static** method of a subclass: it does not carry the base's
/// instance member.
const SUBCLASS_STATIC_THIS: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Sub extends Box {\n  static go() { return this.run(); }\n}\n";

/// A conditional construction: `new (c ? A : B)()` reads both branches.
const TERNARY_NEW: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\ndeclare const c: boolean;\nconst x = new (c ? A : B)().run();\n";

/// CRLF line endings around a readable factory result.
const CRLF: &str = "class Box {\r\n  run(): number { return 1; }\r\n}\r\nfunction make(): Box { return new Box(); }\r\nconst a = make().run();\r\n";

/// A factory that is a member of a namespace.
const NS_FACTORY: &str = "class Box {\n  run(): number { return 1; }\n}\nnamespace NS {\n  export function make(): Box { return new Box(); }\n}\nconst a = NS.make().run();\n";

/// Two same-named classes, the inner one nested in a function: the two members
/// stay apart.
const NESTED_SAME_NAME: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction f() {\n  class Box {\n    run(): number { return 2; }\n  }\n  const inner = new Box();\n  return inner.run();\n}\nconst outer = new Box();\nouter.run();\n";

/// A type parameter shadowing the member's class name: the access is TS2339 in
/// the reference, so the declaration stands alone.
const GENERIC_SHADOW: &str = "class Box {\n  run(): number { return 1; }\n}\nfunction make<Box>(x: Box): Box { return x; }\nconst a = make(1).run();\n";

/// A declared result that is a type alias to another body while the body returns
/// the member's: the alias target decides, so the access is `Other`'s.
const ALIAS_OTHER_BODY_BOX: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\ntype Alias = Other;\nfunction make(): Alias { return new Box(); }\nconst a = make().run();\n";

/// A factory whose **declared** result is `annotation` while its body returns
/// `new Box()`, under a same-named parameter shield and with an unrelated
/// construction. Occurrences of `run`: `` the declaration, `` the shield,
/// `` the shielded access, `` `b.run`.
fn unreadable_result_factory(annotation: &str) -> String {
    format!(
        "class Box {{\n  run(): number {{ return 1; }}\n}}\nfunction make(): {annotation} {{ return new Box(); }}\nfunction f(run: number) {{\n  return make().run();\n}}\nconst b = new Box();\nb.run();\n"
    )
}

// -------------------------------------------------- the readable-source family

/// An annotated parameter, an annotated field and a member read of `this`: the
/// three shapes whose type is a **written annotation** all join one set, and the
/// applied text has no stale spelling left.
#[test]
fn annotated_parameter_field_and_this_chain_receivers() {
    let files = [("lib.ets", ANNOTATED)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[
        ("lib.ets", 0),
        ("lib.ets", 1),
        ("lib.ets", 2),
        ("lib.ets", 3),
    ]);
    for caret in 0..4 {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            expected,
            "the annotation family answers the reference's four tokens (caret {caret})"
        );
    }
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        ANNOTATED_APPLIED
    );
}

/// `x?: Box`, `x: Box | null`, `x: Box | undefined`, `x!: Box` and the `this`
/// field reads of all three: the reference type-checks through the nullish union
/// (and reports TS18048 on the unguarded ones), so every receiver reads the
/// instance member.
#[test]
fn optional_union_and_definite_assignment_receivers() {
    let files = [("lib.ets", OPTIONAL_UNION)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[
        ("lib.ets", 0),
        ("lib.ets", 1),
        ("lib.ets", 2),
        ("lib.ets", 3),
        ("lib.ets", 4),
        ("lib.ets", 5),
        ("lib.ets", 6),
    ]);
    for caret in 0..7 {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            expected,
            "the nullish-union family answers all seven tokens (caret {caret})"
        );
    }
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        OPTIONAL_UNION_APPLIED
    );
}

/// A factory's **declared result**: `function make(): Box` from its return
/// annotation, `function infer() { return new Box(); }` from its own `return`,
/// and `alias()` — a **factory chain**, i.e. a factory whose own body returns
/// another factory's result, not a type alias: a declared result that is a type
/// alias to another body is decided by the alias target instead
/// ([`a_type_alias_result_is_decided_by_its_target`]). The access caret resolves
/// to the member too, so the set does not depend on which token the caret sits
/// on.
#[test]
fn factory_results_annotated_inferred_and_aliased() {
    let files = [("lib.ets", FACTORY)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[
        ("lib.ets", 0),
        ("lib.ets", 1),
        ("lib.ets", 2),
        ("lib.ets", 3),
    ]);
    for caret in 0..4 {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            expected,
            "every factory result joins the set (caret {caret})"
        );
    }
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        FACTORY_APPLIED
    );
}

/// One- and two-step value chains: `makeHolder().box.run()` reads a member of the
/// factory's result, and `h.box.run()` a member of a declared value.
#[test]
fn factory_and_member_chains() {
    let files = [("lib.ets", FACTORY_CHAIN)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[
        ("lib.ets", 0),
        ("lib.ets", 1),
        ("lib.ets", 2),
        ("lib.ets", 3),
    ]);
    for caret in 0..4 {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            expected,
            "a chain over a provable value joins the set (caret {caret})"
        );
    }
}

/// `new C().run()`, `(new C()).run()`, `((new C())).run()` and the
/// namespace-qualified `new NS.C().run()` / `(new NS.C()).run()`: a qualified
/// name reads a **type**, so `NS.Inner`'s `run` stays its own set while the two
/// same-named members never merge.
#[test]
fn constructions_parenthesised_and_namespaced() {
    let files = [("lib.ets", CONSTRUCTION)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let outer = pairs(&[
        ("lib.ets", 0),
        ("lib.ets", 2),
        ("lib.ets", 3),
        ("lib.ets", 4),
    ]);
    let inner = pairs(&[("lib.ets", 1), ("lib.ets", 5), ("lib.ets", 6)]);
    for caret in [0usize, 2, 3, 4] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            outer,
            "the Box construction family answers its own set (caret {caret})"
        );
    }
    for caret in [1usize, 5, 6] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            inner,
            "the NS.Inner construction family answers its own set (caret {caret})"
        );
    }
}

/// The deepest nesting of redundant parentheses (`((((new Box())))).run()`)
/// still reads the construction inside them: the wrapper is stripped, not a
/// depth-limit casualty.
#[test]
fn deep_parentheses_read_the_construction_inside() {
    let files = [("lib.ets", DEEP_PARENS)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ets", 0), ("lib.ets", 1)]);
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        expected
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        expected
    );
}

// --------------------------------------------------------------- the heritage

/// `this` inside a subclass of the member's own body, in the declaring file: the
/// heritage clause is the readable source, and the unrelated `Other` keeps its
/// own same-named member.
#[test]
fn subclass_this_in_the_declaring_file() {
    let files = [("lib.ets", SUBCLASS_THIS)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let base = pairs(&[("lib.ets", 0), ("lib.ets", 1)]);
    let other = pairs(&[("lib.ets", 2), ("lib.ets", 3)]);
    assert_eq!(renamed_pairs(&project, "lib.ets", &files, "run", 0), base);
    assert_eq!(renamed_pairs(&project, "lib.ets", &files, "run", 1), base);
    assert_eq!(renamed_pairs(&project, "lib.ets", &files, "run", 2), other);
    assert_eq!(renamed_pairs(&project, "lib.ets", &files, "run", 3), other);
}

/// `this` inside a subclass the **importing** file declares: the heritage chain
/// crosses the import binding, the closed declaring file is enumerated, and the
/// page's unrelated body stays out. The applied text of the page is spelled out —
/// no stale spelling of the member survives in it.
#[test]
fn subclass_this_in_an_importing_file() {
    let files = [("lib.ets", LIB_BASE), ("page.ets", PAGE_SUBCLASS)];
    // Both documents open: the carets of both files are reachable, and the
    // declaring file's enumeration reaches the open importer as well as the
    // closed one (the state below).
    let open = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    // The declaring file **closed** and preloaded: only the page's own carets
    // are reachable, and the answer must be the same set.
    let closed = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["page.ets"],
        preload: true,
    }
    .build();
    let base = pairs(&[
        ("lib.ets", 0),
        ("lib.ets", 1),
        ("page.ets", 0),
        ("page.ets", 3),
    ]);
    let unrelated = pairs(&[("page.ets", 1), ("page.ets", 2)]);
    // From the declaring file's declaration caret, from its subclass's `this`,
    // and from the page's subclass `this` and `b.run()`: one answer.
    for (rel, caret) in [
        ("lib.ets", 0usize),
        ("lib.ets", 1),
        ("page.ets", 0),
        ("page.ets", 3),
    ] {
        assert_eq!(
            renamed_pairs(&open, rel, &files, "run", caret),
            base,
            "the heritage chain answers one set from {rel}#{caret}"
        );
    }
    for caret in [0usize, 3] {
        assert_eq!(
            renamed_pairs(&closed, "page.ets", &files, "run", caret),
            base,
            "the closed declaring file's tokens are enumerated too (caret {caret})"
        );
    }
    for caret in [1usize, 2] {
        assert_eq!(
            renamed_pairs(&open, "page.ets", &files, "run", caret),
            unrelated,
            "the page's unrelated body keeps its own member (caret {caret})"
        );
    }
    assert_eq!(
        applied(&open, "page.ets", &files, "run", 0),
        PAGE_SUBCLASS_APPLIED
    );
}

// --------------------------------------------------------- shielded receivers

/// The **silent miss** these pins guard against: a readable factory result
/// shielded by a same-named parameter. The member's set keeps the access, and
/// the parameter's own rename stays apart — the reference's two answers.
#[test]
fn a_shielded_factory_receiver_joins_the_member_set() {
    let files = [("lib.ets", SHIELDED)];
    // The declaring class is published by no export path, so the member rename
    // is local and needs no table: the single-file hand-feel this shape keeps.
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: false,
    }
    .build();
    let member = pairs(&[("lib.ets", 0), ("lib.ets", 2), ("lib.ets", 3)]);
    for caret in [0usize, 2, 3] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            member,
            "the shielded access is the member's, from caret {caret}"
        );
    }
    // The shield itself is a different symbol: its own rename rewrites it alone.
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1)])
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        SHIELDED_APPLIED
    );
    assert!(
        !SHIELDED_APPLIED.contains("make().run()"),
        "the applied text keeps no stale spelling of the member"
    );
}

/// A factory declared in a **third module**: the page imports the factory, the
/// factory imports the body, and the edit set spans the declaring module and the
/// page while the factory module keeps no spelling of the member.
#[test]
fn a_factory_declared_in_a_third_module() {
    let files = [
        ("lib.ets", LIB_THIRD),
        ("factory.ets", FACTORY_THIRD),
        ("page.ets", PAGE_THIRD),
    ];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[
        ("lib.ets", 0),
        ("page.ets", 0),
        ("page.ets", 1),
        ("page.ets", 2),
        ("page.ets", 3),
    ]);
    for (rel, caret) in [
        ("lib.ets", 0usize),
        ("page.ets", 0),
        ("page.ets", 1),
        ("page.ets", 2),
        ("page.ets", 3),
    ] {
        assert_eq!(
            renamed_pairs(&project, rel, &files, "run", caret),
            expected,
            "the third-module factory answers one set from {rel}#{caret}"
        );
    }
}

/// The shape `R0-MEMBER-VALUE-EXPORT-REACHABILITY` arbitrated, with its
/// **call-result** half read as the table's question: the declaring module
/// exports `export function make(): Box`, and the page spells both
/// `new Box().run()` (the body's own name, so the type edge covers it) and
/// `make().run()` (the exported value's result). The page's second spelling is
/// one the occurrence scan reads back, so the route is the **file table's**
/// question: the unproven table refuses it with the table's own message, and the
/// complete table answers the whole set — the declaration and *both* page
/// spellings. This is the contrast to
/// [`a_factory_declared_in_a_third_module`], where no value route exists at all:
/// the same answer, reached through a preload rather than through the third
/// module.
#[test]
fn a_value_export_route_needs_the_table_and_then_answers_exactly() {
    let files = [("lib.ets", LIB_FACTORY), ("page.ets", PAGE_FACTORY)];
    let expected = pairs(&[("lib.ets", 0), ("page.ets", 0), ("page.ets", 1)]);
    let unproven = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: false,
    }
    .build();
    let error = refused(&unproven, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(IncompleteProject(message)) = &error else {
        panic!("the call-result route waits for the table: {error:?}");
    };
    assert!(
        message.contains("project file table is incomplete"),
        "the unproven table refuses it as the table's question, not the shape's: {message}"
    );

    let answered = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&answered, "lib.ets", &files, "run", 0),
        expected,
        "the exported factory result answers the declaration and both page spellings"
    );
    assert_eq!(
        renamed_pairs(&answered, "page.ets", &files, "run", 1),
        expected,
        "and the page's `make().run()` caret answers the same one set"
    );
    assert_eq!(
        applied(&answered, "lib.ets", &files, "run", 0),
        LIB_FACTORY.replace("run", "renamed"),
        "the applied declaring file renames the member"
    );
    assert_eq!(
        applied_in(&answered, "lib.ets", &files, "run", 0, "page.ets"),
        PAGE_FACTORY.replace("run", "renamed"),
        "and the applied page renames its own two spellings, so nothing is left stale"
    );
}

// ------------------------------------------------------- union-typed receivers

/// A factory whose **declared result is a union**: the union decides, not the
/// body's `return`. With every constituent carrying the member the access stays
/// in the set (the reference answers `{0, 2}` from the declaration caret and
/// `{0, 1, 2}` from the access), and with one constituent that provably has no
/// member of the name the access is not the member's (the reference answers the
/// declaration alone and reports `NO_RENAME_INFO` for the access) — in neither
/// case may the body's own `return` narrow the declared type. The access caret
/// answers that union identity too: every constituent's declaration plus the
/// access itself, pinned by
/// [`a_union_result_access_caret_answers_every_constituent`] and, on every
/// navigation axis at once, by
/// [`a_union_access_caret_projects_one_identity_on_every_navigation_axis`] —
/// which is what closed `R0-MEMBER-RECEIVER-UNION-CARET` here.
#[test]
fn a_union_result_is_decided_by_its_constituents() {
    let files = [("lib.ets", UNION_OTHER_RETURNS_OTHER)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ets", 0), ("lib.ets", 2)]);
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        expected,
        "every constituent carries the member: the access stays in the set"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        UNION_OTHER_RETURNS_OTHER_APPLIED,
        "the applied text renames the declaration and the access"
    );

    // The other constituent's own member is a different symbol: its rename
    // rewrites its declaration and the same access (the reference's `{1, 2}`).
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("lib.ets", 2)])
    );

    let files = [("lib.ets", UNION_OTHER_NO_RUN)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0)]),
        "a constituent with no member of the name takes the access out of the set"
    );
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(UNION_OTHER_NO_RUN, "run", 1),
        ),
        None,
        "and the access advertises no rename"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(UNION_OTHER_NO_RUN, "run", 1),
            NEW_NAME,
        ),
        Ok(None),
        "the access answers no rename at all"
    );
}

/// An annotation this layer **cannot read as an instance** (`Box[]`) is not "no
/// annotation": the body's `return new Box()` must not prove an instance the
/// declaration denies. The shape reader decides it: an array of the body is
/// provably not the body, so the access is excluded and the member's own rename
/// is answered — which is the reference's answer:
///
/// ```text
/// Box.run's caret -> {} (the declaration alone)
/// the access       -> NO_RENAME_INFO, TS2339
/// ```
///
/// The invariant this pin protects — the reader never falls through to the
/// body's `return` — is asserted directly: the answered set contains no access,
/// and the applied text keeps `make().run()`.
#[test]
fn an_unreadable_result_annotation_is_not_no_annotation() {
    let files = [("lib.ets", ARRAY_RESULT_BODY_RETURNS_BOX)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert!(project.snapshot().project_inputs_complete());
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0)]),
        "the array result's member rename answers its declaration alone"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        ARRAY_RESULT_BODY_RETURNS_BOX.replace("run(): number", "renamed(): number"),
        "and the applied text keeps `make().run()`: the return never proves an \
         instance the annotation denies"
    );
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(ARRAY_RESULT_BODY_RETURNS_BOX, "run", 1),
        ),
        None,
        "the access advertises no rename (the reference's NO_RENAME_INFO)"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(ARRAY_RESULT_BODY_RETURNS_BOX, "run", 1),
            NEW_NAME,
        ),
        Ok(None),
        "and the access answers no rename"
    );
}

// --------------------------------------------- value-flow access carets

/// A value-flow access the layer cannot prove is **no lexical binding**: the
/// caret on `make().run()` answers no rename at all (never the same-named
/// parameter's), and the parameter's own rename rewrites the parameter and
/// nothing else. A lexical fallback would answer `{parameter, access}` — the
/// applied text would rename the parameter and the access while the member kept
/// its name, i.e. broken code.
///
/// The fixtures are the **unreadable** factories: an arrow and an object-literal
/// method whose bodies return a call no declaration spells. The **readable**
/// factories (`() => new Box()`, `{ make(): Box { … } }`) are provable since
/// `R0-MEMBER-FACTORY-EXPRESSION` / `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT` and
/// are covered by [`the_factory_result_access_caret_answers_the_member_set`].
#[test]
fn an_unprovable_value_flow_access_is_no_lexical_binding() {
    for (label, text, applied_text) in [
        (
            "arrow factory",
            ARROW_FACTORY_UNREADABLE,
            ARROW_FACTORY_UNREADABLE_PARAM_APPLIED,
        ),
        (
            "object-literal method",
            OBJECT_METHOD_FACTORY_UNREADABLE,
            OBJECT_METHOD_FACTORY_UNREADABLE_PARAM_APPLIED,
        ),
    ] {
        let files = [("lib.ets", text)];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        // The member's own rename still refuses: the shape is undecidable.
        assert!(
            matches!(
                refused(&project, "lib.ets", &files, "run", 0),
                RenameError::IncompleteProject(_)
            ),
            "{label}: the member's rename refuses"
        );
        // The **access caret** answers no rename at all.
        let access = position_of(text, "run", 2);
        assert_eq!(
            prepare_rename(&project.snapshot(), &project.uri("lib.ets"), access),
            None,
            "{label}: the access caret advertises nothing"
        );
        assert_eq!(
            rename(
                &project.snapshot(),
                &project.uri("lib.ets"),
                access,
                NEW_NAME
            ),
            Ok(None),
            "{label}: the access caret answers no rename"
        );
        // The parameter's own rename rewrites the parameter alone, so the
        // applied text keeps the access (and the member) as they were.
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 1)]),
            "{label}: the parameter's rename is the parameter's"
        );
        assert_eq!(
            applied(&project, "lib.ets", &files, "run", 1),
            applied_text,
            "{label}: the applied text keeps the access and breaks nothing"
        );
    }
    // A **union result's** access is provable, unlike the factories above: the
    // member's constituent carets answer exactly (see
    // [`a_unioned_receiver_with_a_shield_answers_every_constituent`]) **and**
    // the access caret answers every constituent at once rather than picking one
    // branch or falling back to the shield
    // (`R0-MEMBER-RECEIVER-UNION-CARET`).
    let files = [("lib.ets", UNION_SHIELDED)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 3),
        pairs(&[
            ("lib.ets", 0),
            ("lib.ets", 1),
            ("lib.ets", 3),
            ("lib.ets", 4)
        ]),
        "a union result's access caret answers every constituent and the access"
    );
    assert!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(UNION_SHIELDED, "run", 3),
        )
        .is_some(),
        "and advertises the rename"
    );
}

// ------------------------------------------------------------ fail-closed arm

/// A factory whose **own body** spells no readable result must still **refuse**
/// the whole rename: no scope binds the head of `make()` / `f.make()`, so the
/// declaring file's lexical rule cannot place the access, and answering the rest
/// of the set would leave it stale. Both fixtures carry a same-named parameter,
/// which is exactly what a lexical fallback would swallow silently.
///
/// The **readable** arrow and object-literal method are no longer this shape
/// (`R0-MEMBER-FACTORY-EXPRESSION` / `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`);
/// the fixtures here return a call no declaration spells, which no reader can
/// prove, so the fail-closed arm still has a subject.
#[test]
fn an_unprovable_factory_refuses_instead_of_dropping_the_spelling() {
    for (name, text, line, character) in [
        ("arrow", ARROW_FACTORY_UNREADABLE, 6u32, 16u32),
        (
            "object-method",
            OBJECT_METHOD_FACTORY_UNREADABLE,
            6u32,
            18u32,
        ),
    ] {
        let files = [("lib.ets", text)];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        // The preload enumerates the fixture, so the refusal is the shape's and
        // not the table's.
        assert!(project.snapshot().project_inputs_complete());
        assert!(
            rename_requires_complete_project(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(text, "run", 0),
            ),
            "the unprovable access makes the rename need a complete table ({name})"
        );
        assert_eq!(
            prepare_rename(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(text, "run", 0),
            ),
            None,
            "prepareRename must not advertise a refused rename ({name})"
        );
        let error = refused(&project, "lib.ets", &files, "run", 0);
        let RenameError::IncompleteProject(IncompleteProject(message)) = &error else {
            panic!("the shape refuses with the member-use message ({name}): {error:?}");
        };
        assert!(
            message.contains(&format!("lib.ets:{line}+{character}")),
            "the refusal names the undecidable access ({name}): {message}"
        );
        assert!(
            message.ends_with(
                "cannot be resolved to this member, so the edit set would leave it stale; member rename is limited to members whose every same-named access resolves to the type body"
            ),
            "the refusal is the fail-closed member-use message ({name}): {message}"
        );
        assert_eq!(
            std::fs::read_to_string(project.path("lib.ets")).expect("the fixture is on disk"),
            text,
            "a refusal writes nothing ({name})"
        );
    }
}

// ------------------------------------------------------------ async factories

/// A one-member `Box` plus a factory **initializer** line and the `make()`
/// access it feeds: the shape the async/plain contrast below shares. `signature`
/// is the whole declarator, so the same fixture is written with and without
/// `async`. Occurrences of `run`: `` the declaration, `` the access.
fn factory_initializer_source(signature: &str) -> String {
    format!(
        "class Box {{\n  run(): number {{ return 1; }}\n}}\n{signature}\nconst a = make().run();\n"
    )
}

/// **`async` hands out a `Promise<T>`**, not the body the factory returns:
/// `make()` in `const make = async () => new Box();` produces a `Promise<Box>`,
/// so `make().run()` is not `Box.run`'s access and the precise identity axis
/// must **fail closed** on the attribute rather than approximate the promise
/// away (`R0-MEMBER-FACTORY-EXPRESSION`). The access caret answers no rename and
/// the member's own rename refuses rather than leave that token stale.
///
/// Both identity doors are exercised: the concise arrow and the un-annotated
/// function expression are read by the result-body reader, while the
/// **annotated** function expression is read first by the written-annotation
/// axis ([`Navigation::declaration_result_annotation_start`]), whose value
/// declarator arm the `async` attribute must also close — `Box {` is a type
/// boundary, so that annotation is otherwise read as the call's result. The
/// non-async twins of every shape keep answering the member's set, so the
/// attribute decides the answer, not the function-like shape.
#[test]
fn an_async_factory_result_is_a_promise_not_the_body() {
    for (label, signature) in [
        ("async arrow", "const make = async () => new Box();"),
        (
            "async function expression",
            "const make = async function () { return new Box(); };",
        ),
        (
            "async annotated arrow",
            "const make = async (): Box => new Box();",
        ),
        (
            "async annotated function expression",
            "const make = async function (): Box { return new Box(); };",
        ),
    ] {
        let text = factory_initializer_source(signature);
        let files = [("lib.ets", text.as_str())];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        // The access caret binds no member: the promise carries no `run`.
        let access = position_of(&text, "run", 1);
        assert_eq!(
            rename(
                &project.snapshot(),
                &project.uri("lib.ets"),
                access,
                NEW_NAME
            ),
            Ok(None),
            "{label}: the async result is a promise, so the access binds no member"
        );
        assert_eq!(
            prepare_rename(&project.snapshot(), &project.uri("lib.ets"), access),
            None,
            "{label}: the access caret advertises no rename"
        );
        // The member's own caret refuses: answering the rest of the set would
        // leave the undecidable access stale.
        let error = refused(&project, "lib.ets", &files, "run", 0);
        let RenameError::IncompleteProject(IncompleteProject(message)) = &error else {
            panic!("{label}: the async access refuses with the member-use message: {error:?}");
        };
        assert!(
            message.contains("cannot be resolved to this member"),
            "{label}: the refusal names the undecidable access: {message}"
        );
    }
    for (label, signature) in [
        ("plain arrow", "const make = () => new Box();"),
        (
            "plain function expression",
            "const make = function () { return new Box(); };",
        ),
        (
            "plain annotated arrow",
            "const make = (): Box => new Box();",
        ),
        (
            "plain annotated function expression",
            "const make = function (): Box { return new Box(); };",
        ),
    ] {
        let text = factory_initializer_source(signature);
        let files = [("lib.ets", text.as_str())];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
            "{label}: without `async` the same shape answers the member's set"
        );
    }
}

// -------------------------------------------------------------- no regression

/// `this` in an arrow held by an object literal stays in the member's set.
#[test]
fn object_literal_held_this_is_not_regressed() {
    let files = [("lib.ets", OBJLIT_THIS)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ets", 0), ("lib.ets", 1)]);
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        expected
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        expected
    );
}

// ------------------------------------------------ state, language and damage

/// The exact **UTF-16 ranges** of a factory fixture whose line carries an emoji
/// and two CJK characters before the receivers: an implementation counting bytes
/// rather than UTF-16 code units fails here, and the ranges must be the ones the
/// reference reports (columns 49 and 20).
#[test]
fn utf16_columns_are_the_protocol_columns() {
    let files = [("lib.ets", UTF16)];
    let open = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]);
    assert_eq!(renamed_pairs(&open, "lib.ets", &files, "run", 0), expected);
    assert_eq!(
        renamed_ranges(&open, "lib.ets", &files, "run", 1),
        vec![
            range_of(UTF16, "run", 0),
            range_of(UTF16, "run", 1),
            range_of(UTF16, "run", 2),
        ],
        "the ranges are UTF-16 columns: the emoji counts two units"
    );
    assert_eq!(
        range_of(UTF16, "run", 1),
        lsp_types::Range {
            start: lsp_types::Position {
                line: 4,
                character: 49,
            },
            end: lsp_types::Position {
                line: 4,
                character: 52,
            },
        },
        "the reference's own column for the emoji line"
    );
    assert_eq!(
        range_of(UTF16, "run", 2),
        lsp_types::Range {
            start: lsp_types::Position {
                line: 5,
                character: 20,
            },
            end: lsp_types::Position {
                line: 5,
                character: 23,
            },
        }
    );
}

/// The factory family in a **TypeScript** module and in a **JavaScript** module:
/// the same readable sources answer the same sets.
#[test]
fn typescript_and_javascript_modules_answer_the_same() {
    let ts = [("lib.ts", FACTORY_TS)];
    let project = Shape {
        language: LanguageKind::TypeScript,
        files: &ts,
        open: &["lib.ts"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ts", 0), ("lib.ts", 1), ("lib.ts", 2), ("lib.ts", 3)]);
    for caret in 0..4 {
        assert_eq!(
            renamed_pairs(&project, "lib.ts", &ts, "run", caret),
            expected,
            "the TypeScript module answers the factory family (caret {caret})"
        );
    }

    let js = [("lib.js", FACTORY_JS)];
    let project = Shape {
        language: LanguageKind::TypeScript,
        files: &js,
        open: &["lib.js"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.js", 0), ("lib.js", 1), ("lib.js", 2)]);
    for caret in 0..3 {
        assert_eq!(
            renamed_pairs(&project, "lib.js", &js, "run", caret),
            expected,
            "the JavaScript module answers the factory family (caret {caret})"
        );
    }
}

/// A **damaged** factory (an unterminated body, the `}` of `make` missing): the
/// layer still reads the factory's own `return new Box()` and answers the
/// **whole** set, and a damaged file that defeated the proof would have to
/// refuse — never answer a subset. The exact set is pinned, so a change that
/// drops the access here fails this pin.
#[test]
fn a_damaged_factory_answers_the_whole_set_or_refuses() {
    let files = [("lib.ets", DAMAGED_FACTORY)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let answer = rename(
        &project.snapshot(),
        &project.uri("lib.ets"),
        position_of(DAMAGED_FACTORY, "run", 0),
        NEW_NAME,
    );
    let whole = pairs(&[("lib.ets", 0), ("lib.ets", 1)]);
    let edits = match answer {
        // A damage that hides the result refuses by shape, naming the access
        // rather than answering the declaration token alone.
        Err(error) => {
            let RenameError::IncompleteProject(IncompleteProject(message)) = &error else {
                panic!("a damaged fixture refuses with the member-use message: {error:?}");
            };
            assert!(
                message.contains("lib.ets:4+17"),
                "the refusal names the damaged access: {message}"
            );
            return;
        }
        // An `Ok(None)` here would be no verdict at all: the caret is the
        // member's own declaration token in an open document, so "answered
        // nothing" is a failure, not a hedge.
        Ok(None) => panic!("the damaged fixture's declaration caret must resolve"),
        Ok(Some(edit)) => edit,
    };
    assert_eq!(
        edit_pairs(&edits, &files, "run"),
        whole,
        "the damaged factory still proves its result: the declaration and the access, \
         never a partial set"
    );
}

// -------------------------------------------- the widened receiver coverage

/// A declared result and the body's own `return` **disagree**: the annotation is
/// the value's type, so the access stays in `Box.run`'s set even though `make`
/// returns `Other`, and `Other.run`'s rename stays apart.
#[test]
fn a_declared_result_outranks_the_bodys_return() {
    let files = [("lib.ets", ANNOTATION_CONTRADICTS_BODY)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "the annotation keeps the access in Box.run's set"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1)]),
        "Other.run's own rename stays apart"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        ANNOTATION_CONTRADICTS_BODY
            .replace(
                "run(): number { return 1; }",
                "renamed(): number { return 1; }"
            )
            .replace("make().run()", "make().renamed()"),
        "the applied text renames Box's declaration and the access, never Other's"
    );
}

/// A union result reads the same set whatever constituent the body's `return`
/// names: the declared union, not the body, decides.
#[test]
fn a_union_result_reads_the_same_whatever_its_body_returns() {
    for text in [UNION_BODY_RETURNS_MEMBER, UNION_OTHER_RETURNS_OTHER] {
        let files = [("lib.ets", text)];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 0),
            pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
            "Box.run keeps the access whatever the body returns"
        );
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 1), ("lib.ets", 2)]),
            "and the union collapses onto Other.run too"
        );
    }
}

/// A union result with a same-named parameter shield: each constituent's caret
/// answers its own member's set, the access joins both, and the shield stays its
/// own symbol.
#[test]
fn a_unioned_receiver_with_a_shield_answers_every_constituent() {
    let files = [("lib.ets", UNION_SHIELDED)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let box_set = pairs(&[("lib.ets", 0), ("lib.ets", 3), ("lib.ets", 4)]);
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        box_set,
        "Box.run keeps its declaration, the access and `b.run()`"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 4),
        box_set,
        "`b.run()` answers Box.run's set"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("lib.ets", 3)]),
        "Other.run keeps its declaration and the access"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 2),
        pairs(&[("lib.ets", 2)]),
        "and the shield is still its own symbol"
    );
}

/// A three-constituent union: every constituent's caret answers the access
/// beside its own declaration, and the shield stays alone.
#[test]
fn a_three_constituent_union_answers_each_members_own_set() {
    let files = [("lib.ets", UNION_THREE)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let box_set = pairs(&[("lib.ets", 0), ("lib.ets", 4), ("lib.ets", 5)]);
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        box_set
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 5),
        box_set
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("lib.ets", 4)])
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 2),
        pairs(&[("lib.ets", 2), ("lib.ets", 4)])
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 3),
        pairs(&[("lib.ets", 3)])
    );
}

/// A factory result stored in a const declarator joins the member's set even
/// under a same-named shield, and the shield stays apart.
#[test]
fn a_const_declarator_of_a_factory_result_joins_the_member_set() {
    let files = [("lib.ets", VALUE_FLOW_CONST)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    for caret in [0usize, 2] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
            "`const b = make(); b.run()` joins the member's set (caret {caret})"
        );
    }
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1)]),
        "and the shield stays apart"
    );
}

/// A construction of a subclass that declares no member of its own inherits the
/// base's member.
#[test]
fn a_bare_subclass_construction_inherits_the_member() {
    let files = [("lib.ets", INHERIT_NEARER)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    for caret in [0usize, 1] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
            "`new Mid()` inherits the base member (caret {caret})"
        );
    }
}

/// A member read of an object literal's field holding the body joins the
/// member's set.
#[test]
fn a_member_read_of_an_object_literals_field_joins_the_member_set() {
    let files = [("lib.ets", OBJLIT_FIELD_HOLDER)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    for caret in [0usize, 1] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
            "`holder.box.run()` joins the member's set (caret {caret})"
        );
    }
}

/// A static `this` does not carry the base's instance member: the declaration
/// stands alone and the access advertises no rename.
#[test]
fn a_static_this_is_not_an_instance_receiver() {
    let files = [("lib.ets", SUBCLASS_STATIC_THIS)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0)]),
        "the instance declaration's caret answers its own token alone"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(SUBCLASS_STATIC_THIS, "run", 1),
            NEW_NAME,
        ),
        Ok(None),
        "the static `this.run()` answers no rename"
    );
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(SUBCLASS_STATIC_THIS, "run", 1),
        ),
        None,
        "and prepareRename does not advertise it"
    );
}

/// A conditional construction is decided by both branches: `A`'s caret answers
/// its declaration and the access, `B`'s its declaration alone, and the access
/// answers `A`'s set — so the shape needs no completeness table.
#[test]
fn a_conditional_construction_is_decided_by_its_branches() {
    let files = [("lib.ets", TERNARY_NEW)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "`A.run`'s caret answers A's declaration and the access"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1)]),
        "and `B.run`'s caret answers B's declaration alone"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 2),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "the access caret answers the branch the reference names"
    );
    assert!(
        !rename_requires_complete_project(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(TERNARY_NEW, "run", 0),
        ),
        "the decided shape does not need the completeness table"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        TERNARY_NEW
            .replace(
                "run(): number { return 1; }",
                "renamed(): number { return 1; }"
            )
            .replace(".run();", ".renamed();"),
        "the applied text rewrites A's declaration and the access, never B's"
    );
}

/// A namespace-member factory's declared result is readable, from either caret.
#[test]
fn a_namespace_member_factory_result_is_readable() {
    let files = [("lib.ets", NS_FACTORY)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ets", 0), ("lib.ets", 1)]);
    for caret in [0usize, 1] {
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", caret),
            expected,
            "the namespace-member factory answers one set (caret {caret})"
        );
    }
}

/// Two same-named classes, the inner one nested in a function, stay apart: the
/// outer member's rename never rewrites the nested class's access.
#[test]
fn a_nested_same_named_class_does_not_merge_into_the_outer_member() {
    let files = [("lib.ets", NESTED_SAME_NAME)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 3)]),
        "the outer member's set is its declaration and `outer.run()`"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("lib.ets", 2)]),
        "and the nested member answers its own declaration and access"
    );
}

/// A type parameter shadowing the member's class name is not the class: the
/// declaration stands alone and the access advertises no rename.
#[test]
fn a_shadowing_type_parameter_does_not_capture_the_member() {
    let files = [("lib.ets", GENERIC_SHADOW)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0)]),
        "the member declaration is still renamable alone"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(GENERIC_SHADOW, "run", 1),
            NEW_NAME,
        ),
        Ok(None),
        "the access is not the member's"
    );
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(GENERIC_SHADOW, "run", 1),
        ),
        None,
        "and prepareRename does not advertise it"
    );
}

/// A declared result that is a type alias to another body is decided by the
/// alias target: `Box.run`'s caret answers its declaration, `Other.run`'s the
/// access.
#[test]
fn a_type_alias_result_is_decided_by_its_target() {
    let files = [("lib.ets", ALIAS_OTHER_BODY_BOX)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0)]),
        "`Alias = Other` makes the access Other's, so Box.run's caret answers its declaration"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("lib.ets", 2)]),
        "and Other.run's caret answers the access"
    );
}

/// Every result annotation the layer cannot read as an instance (`Box[]`,
/// `Array<Box>`, `[Box]`, `Promise<Box>`, `() => Box`, `keyof Box`, `typeof
/// Box`) is a **present** annotation, not "no annotation": the shield stays its
/// own symbol, the access caret advertises nothing, and the member's own rename
/// either answers the reference's `{0, 3}` or refuses — it never reaches the
/// access through the body's `return`.
#[test]
fn an_unreadable_result_annotation_never_reaches_the_access() {
    for annotation in [
        "Box[]",
        "Array<Box>",
        "[Box]",
        "Promise<Box>",
        "() => Box",
        "keyof Box",
        "typeof Box",
    ] {
        let text = unreadable_result_factory(annotation);
        let files = [("lib.ets", text.as_str())];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 1),
            pairs(&[("lib.ets", 1)]),
            "`{annotation}`: the shield keeps its own rename"
        );
        assert_eq!(
            rename(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(&text, "run", 2),
                NEW_NAME,
            ),
            Ok(None),
            "`{annotation}`: the access caret answers no rename"
        );
        assert_eq!(
            prepare_rename(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(&text, "run", 2),
            ),
            None,
            "`{annotation}`: and prepareRename does not advertise it"
        );
        for caret in [0usize, 3] {
            match rename(
                &project.snapshot(),
                &project.uri("lib.ets"),
                position_of(&text, "run", caret),
                NEW_NAME,
            ) {
                Ok(Some(edit)) => assert_eq!(
                    edit_pairs(&edit, &files, "run"),
                    pairs(&[("lib.ets", 0), ("lib.ets", 3)]),
                    "`{annotation}`: an answered member rename is the reference's {{0,3}} \
                     (caret {caret}) — never the access at "
                ),
                Err(RenameError::IncompleteProject(_)) => {}
                other => panic!(
                    "`{annotation}`: the member's caret must answer the reference's set or \
                     refuse, got {other:?}"
                ),
            }
        }
    }
}

/// CRLF line endings keep the reference's ranges: the access sits at `4+17`.
#[test]
fn crlf_line_endings_keep_the_reference_ranges() {
    let files = [("lib.ets", CRLF)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
        "the CRLF factory answers the whole set"
    );
    assert_eq!(
        renamed_ranges(&project, "lib.ets", &files, "run", 1),
        vec![range_of(CRLF, "run", 0), range_of(CRLF, "run", 1)],
        "and the ranges are the reference's"
    );
    assert_eq!(
        range_of(CRLF, "run", 1),
        lsp_types::Range {
            start: lsp_types::Position {
                line: 4,
                character: 17,
            },
            end: lsp_types::Position {
                line: 4,
                character: 20,
            },
        },
        "the reference's CRLF column"
    );
}

// --------------------------------------------------------- resolved residuals

/// `R0-MEMBER-FACTORY-EXPRESSION` / `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT`,
/// **resolved**: a function-expression factory's and an object-literal method's
/// declared result are read, so the residual shapes' access caret answers the
/// member's `{0, 2, 3}` — the declaration, the access and `b.run()` — exactly as
/// the reference does.
#[test]
fn the_factory_result_access_caret_answers_the_member_set() {
    for (label, text) in [
        ("arrow factory", ARROW_FACTORY_SHIELDED),
        ("object-literal method", OBJECT_METHOD_FACTORY_SHIELDED),
    ] {
        let files = [("lib.ets", text)];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 2),
            pairs(&[("lib.ets", 0), ("lib.ets", 2), ("lib.ets", 3)]),
            "{label}: the reference answers the member's declaration, the access and `b.run()`"
        );
    }
}

/// **`R0-MEMBER-RECEIVER-UNION-CARET`**: a union result's **access** caret
/// answers every constituent's declaration plus the access itself, where the
/// single-body axis used to drop the union before the caret could read it. The
/// declaration carets answer their own member's set exactly (see
/// [`a_unioned_receiver_with_a_shield_answers_every_constituent`]); the access
/// caret is the one that names all of them at once, and a rename rewrites the
/// union rather than a partial edit of one branch.
#[test]
fn a_union_result_access_caret_answers_every_constituent() {
    for (label, text, access, expected) in [
        (
            "Box | Other, body returns Other",
            UNION_OTHER_RETURNS_OTHER,
            2usize,
            pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]),
        ),
        (
            "Box | Other, body returns Box",
            UNION_BODY_RETURNS_MEMBER,
            2,
            pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]),
        ),
        (
            "Box | Other | Third",
            UNION_THREE,
            4,
            pairs(&[
                ("lib.ets", 0),
                ("lib.ets", 1),
                ("lib.ets", 2),
                ("lib.ets", 4),
                ("lib.ets", 5),
            ]),
        ),
        (
            "Box | Other with a shield",
            UNION_SHIELDED,
            3,
            pairs(&[
                ("lib.ets", 0),
                ("lib.ets", 1),
                ("lib.ets", 3),
                ("lib.ets", 4),
            ]),
        ),
    ] {
        let files = [("lib.ets", text)];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets"],
            preload: true,
        }
        .build();
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", access),
            expected,
            "{label}: the reference answers every constituent's declaration from the access caret"
        );
    }
}

/// **One identity at one caret, across the navigation family.** The union
/// result's **access** caret is the exact shape
/// `R0-MEMBER-RECEIVER-UNION-CARET` registered, and the acceptance line for it
/// asks every projected answer to agree on the same token set. `definition`,
/// `references`, `documentHighlight`, `prepareRename` and `rename` are all read
/// from the one anchor this union is carried on, so each assertion below is
/// exact: two declarations, three occurrences, and the access token advertised.
///
/// `hover` and `completion` are **not** asserted here, and neither is claimed:
/// `hover` renders **one** declaration per position (it takes the first entry
/// of the navigation anchor's declaration set) and member `completion` answers
/// from the declared surface, which gives it no union receiver — so neither
/// carries the multi-body identity this axis now does, and closing them is the
/// surface lane's work task. The pull request records both as unverified
/// against the reference rather than pinning them as if they already agreed.
#[test]
fn a_union_access_caret_projects_one_identity_on_every_navigation_axis() {
    let files = [("lib.ets", UNION_OTHER_RETURNS_OTHER)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");
    let text = file_text(&files, "lib.ets");
    let position = position_of(text, "run", 2);

    let declared = vec![range_of(text, "run", 0), range_of(text, "run", 1)];
    let occurrences = vec![
        range_of(text, "run", 0),
        range_of(text, "run", 1),
        range_of(text, "run", 2),
    ];

    let definitions: Vec<lsp_types::Range> = definitions(&snapshot, &uri, position)
        .iter()
        .map(|location| location.range)
        .collect();
    assert_eq!(
        definitions, declared,
        "the access caret names both constituents' declarations"
    );

    let references: Vec<lsp_types::Range> = references(&snapshot, &uri, position, true)
        .iter()
        .map(|location| location.range)
        .collect();
    assert_eq!(
        references, occurrences,
        "and its reference set is the two declarations plus the access"
    );

    let highlighted: Vec<lsp_types::Range> = document_highlight(&snapshot, &uri, position)
        .iter()
        .map(|highlight| highlight.range)
        .collect();
    assert_eq!(
        highlighted, occurrences,
        "`documentHighlight` projects the same identity as the reference set"
    );

    match prepare_rename(&snapshot, &uri, position) {
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder }) => {
            assert_eq!(
                range,
                range_of(text, "run", 2),
                "the access token is what a rename rewrites"
            );
            assert_eq!(placeholder, "run", "with the member's own spelling");
        }
        other => panic!("the union access caret advertises the token it rewrites: {other:?}"),
    }

    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 2),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]),
        "and the rename rewrites exactly those three tokens"
    );
}

/// A consumer that **cannot express several bodies refuses** rather than picking
/// a branch: `make<T>(x: T): Box | T` hands out `Box | T`, and the axis cannot
/// name the type parameter's body, so the union cannot be carried
/// (`R0-MEMBER-RECEIVER-UNION-CARET`). The member's own caret refuses with the
/// readable reason — the access cannot be resolved to this member, so the edit
/// set would leave it stale — and the access caret itself answers no rename
/// rather than silently anchoring on `Box.run`.
#[test]
fn a_consumer_that_cannot_express_several_bodies_refuses() {
    let files = [("lib.ets", UNION_UNNAMEABLE_CONSTITUENT)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    // The member's caret refuses with the shape's own message, which names the
    // undecidable access: answering the rest of the set would leave that token
    // stale.
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the union with an unnameable constituent refuses: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the refusal names the undecidable access: {}",
        message.0
    );
    // The access caret itself answers no rename at all: no branch is silently
    // picked in place of the union the axis could not carry.
    let access = position_of(UNION_UNNAMEABLE_CONSTITUENT, "run", 1);
    assert_eq!(
        prepare_rename(&project.snapshot(), &project.uri("lib.ets"), access),
        None,
        "the access caret cannot express the union, so it advertises nothing"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            access,
            NEW_NAME
        ),
        Ok(None),
        "and answers no rename rather than one constituent's declaration"
    );
}

/// A **cyclic alias** union (`type A = B | Box; type B = A`) names no readable
/// type: the bodies that might carry the member cannot be enumerated, so the
/// axis fails closed instead of looping or picking a constituent. The access
/// caret answers no rename, and the member's own caret refuses with the
/// unprovable-member message that names the undecidable access.
#[test]
fn a_cyclic_alias_union_refuses() {
    let files = [("lib.ets", UNION_ALIAS_CYCLE)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let access = position_of(UNION_ALIAS_CYCLE, "run", 1);
    assert_eq!(
        prepare_rename(&project.snapshot(), &project.uri("lib.ets"), access),
        None,
        "a cyclic alias union's access advertises nothing"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            access,
            NEW_NAME
        ),
        Ok(None),
        "and answers no rename rather than looping or picking a constituent"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the cyclic alias union refuses with its own message: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the member's refusal names the undecidable access: {}",
        message.0
    );
}

// -------------------------------------------------- union-typed member reads

/// `function makeHolder(): Holder | OtherHolder` read through a **member read**
/// (`R0-MEMBER-RECEIVER-UNION-CARET`): `makeHolder().box` names the member of
/// *each* constituent, and `run` the member of the type body each `box`
/// declares. Occurrences: `box` `Holder.box`, `OtherHolder.box`, the
/// access; `run` `Box.run`, `Other.run`, the access.
const UNION_MEMBER_READ: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: Other = new Other();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\n";

/// The union member read renamed from any caret of its set: both declarations
/// and the access.
const UNION_MEMBER_READ_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nclass Other {\n  renamed(): number { return 2; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: Other = new Other();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.renamed();\n";

/// The same union read under a same-named **parameter shield**: `run`
/// `Box.run`, `Other.run`, the parameter, the access.
const UNION_MEMBER_READ_SHIELDED: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: Other = new Other();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nfunction f(run: number) {\n  return makeHolder().box.run();\n}\n";

/// The union member set of [`UNION_MEMBER_READ_SHIELDED`], applied: the shield
/// keeps its own name.
const UNION_MEMBER_READ_SHIELDED_APPLIED: &str = "class Box {\n  renamed(): number { return 1; }\n}\nclass Other {\n  renamed(): number { return 2; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: Other = new Other();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nfunction f(run: number) {\n  return makeHolder().box.renamed();\n}\n";

/// A constituent whose `box` type this layer cannot read (`number`): the member
/// read has no body to carry for it, so the shape must refuse rather than
/// answer `Box.run` alone. `run` `Box.run`, the access.
const UNION_MEMBER_READ_UNREADABLE: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: number = 1;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\n";

/// A constituent that declares no `box`: the union has no such property (the
/// reference reports `TS2339`), so no constituent may claim the access.
const UNION_MEMBER_READ_MISSING: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\n";

/// A **cyclic alias** result (`type A = B | Holder; type B = A`): the head's
/// bodies cannot be enumerated, so the member read fails closed instead of
/// looping or answering the alias's readable part.
const UNION_MEMBER_READ_CYCLE: &str = "class Box {\n  run(): void {}\n}\nclass Holder {\n  box: Box = new Box();\n}\ntype A = B | Holder;\ntype B = A;\nfunction makeHolder(): A { return new Holder(); }\nconst x = makeHolder().box.run();\n";

/// A union that repeats one constituent: the answer is still one occurrence per
/// token, never the same declaration or access twice.
const UNION_MEMBER_READ_REPEATED: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nfunction makeHolder(): Holder | Holder { return new Holder(); }\nconst a = makeHolder().box.run();\n";

/// The union read **across files**: the constituents and their members
/// live in `lib.ets`, while the union-returning helper and the access live on
/// `page.ets`. The reference answers every constituent, so the caret names both
/// `lib.ets` members and the page's access — never an in-file subset.
///
/// The helper is **page-local** on purpose: an exported factory in `lib.ets`
/// raises the independent value-export reachability refusal
/// (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`), which is a different gate and is
/// recorded by [`UNION_MEMBER_READ_LIB_FACTORY`].
const UNION_MEMBER_READ_LIB: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Other {\n  run(): number { return 2; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\n";

const UNION_MEMBER_READ_PAGE: &str = "import { Holder, OtherHolder } from './lib';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\n";

/// The cross-file union read applied from the page's access: both `lib.ets`
/// declarations and the page's access are rewritten.
const UNION_MEMBER_READ_CROSS_APPLIED_LIB: &str = "export class Box {\n  renamed(): number { return 1; }\n}\nexport class Other {\n  renamed(): number { return 2; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\n";

const UNION_MEMBER_READ_CROSS_APPLIED_PAGE: &str = "import { Holder, OtherHolder } from './lib';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.renamed();\n";

/// The same union read with a same-named **parameter shield** on the page: the
/// parameter is its own symbol, and the cross-file access still joins the
/// members' sets (`run` the parameter, the access, its use; `box`
/// the parameter, the access, its use).
const UNION_MEMBER_READ_PAGE_SHIELDED: &str = "import { Holder, OtherHolder } from './lib';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nfunction f() {\n  const run = 1;\n  const box = 2;\n  return makeHolder().box.run() + run + box;\n}\n";

/// The union whose constituents are declared in **two different files**
/// (`holder.ets` / `other.ets`): `run` `Box.run`, `Other.run`; `box`
/// `Holder.box`, `OtherHolder.box`.
const UNION_MEMBER_READ_SPLIT_HOLDER: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\n";

const UNION_MEMBER_READ_SPLIT_OTHER: &str = "import { Box } from './holder';\nexport class Other {\n  run(): number { return 2; }\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\n";

const UNION_MEMBER_READ_SPLIT_PAGE: &str = "import { Holder } from './holder';\nimport { OtherHolder } from './other';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\n";

/// A constituent that declares no `box` (`OtherHolder` is empty): the union has
/// no such property (the reference's `TS2339`), so the cross-file access must
/// fail closed for the whole set — never answer `Holder.box` alone.
const UNION_MEMBER_READ_LIB_MISSING: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n}\n";

/// A **cyclic alias** union result in the page (`type A = B | Holder; type B =
/// A`) with cross-file constituents: the head's bodies cannot be enumerated, so
/// the access fails closed instead of looping or answering the readable part.
const UNION_MEMBER_READ_LIB_CYCLE: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\n";

const UNION_MEMBER_READ_PAGE_CYCLE: &str = "import { Holder } from './lib';\ntype A = B | Holder;\ntype B = A;\nfunction makeHolder(): A { return new Holder(); }\nconst x = makeHolder().box.run();\n";

/// The cross-file member type proven through a **declarator chain of one hop**:
/// `OtherHolder.box` is `chain0`, whose own initializer is `new Other()`, so
/// the member read composes `Other.run` and answers both constituents.
const UNION_MEMBER_READ_LIB_CHAIN_SHORT: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Other {\n  run(): number { return 2; }\n}\nconst chain0 = new Other();\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n  box = chain0;\n}\n";

/// The same shape with a chain **past the declarator budget**
/// ([`Navigation::EXPRESSION_DEPTH`] is four hops): `OtherHolder.box` holds
/// `chain4`, and reaching a readable body through `chain4 → chain3 → chain2 →
/// chain1 → chain0` is five hops, so the member read's closure is not provable
/// and the whole access must refuse — the partial answer is the one outcome this
/// rule forbids.
const UNION_MEMBER_READ_LIB_CHAIN_LONG: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Other {\n  run(): number { return 2; }\n}\nconst chain0 = new Other();\nconst chain1 = chain0;\nconst chain2 = chain1;\nconst chain3 = chain2;\nconst chain4 = chain3;\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n  box = chain4;\n}\n";

/// The independent **value-export reachability** boundary
/// (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`): when the constituents' own module
/// exports the factory, `makeHolder` gives an importer a way to reach the body
/// that declares `box` without naming it, and that gate refuses the `box`
/// rename whatever the file table holds. It is a different gate from (the
/// same refusal fires for a same-file union whose factory is exported), and the
/// composed member read `run` — whose declaring bodies the factory does not
/// name — is still answered.
const UNION_MEMBER_READ_LIB_FACTORY: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Other {\n  run(): number { return 2; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\nexport function makeHolder(): Holder | OtherHolder { return new Holder(); }\n";

const UNION_MEMBER_READ_PAGE_IMPORTED: &str =
    "import { makeHolder } from './lib';\nconst a = makeHolder().box.run();\n";

/// The union member read answers **every** constituent — its own caret, and
/// each constituent's declaration caret, agree with the `box` access caret
/// above them. The member read is the one could not express: it collapsed
/// to the first constituent's `box` body and answered a partial set.
#[test]
fn a_union_member_read_answers_every_constituent() {
    let files = [("lib.ets", UNION_MEMBER_READ)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let every = pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]);
    // The member read's own caret answers both declarations and the access …
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 2),
        every,
        "the member read answers every constituent's `run`, never the first alone"
    );
    // … exactly as the access caret of the `box` read above it does.
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "box", 2),
        every,
        "the access caret above the member read answers the same shape"
    );
    // Each constituent's own declaration caret keeps its own member and the
    // access the union shares.
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 2)]),
        "`Box.run` keeps its declaration and the shared access"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("lib.ets", 2)]),
        "`Other.run` keeps its declaration and the shared access"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 2),
        UNION_MEMBER_READ_APPLIED,
        "the applied text renames both members and the access"
    );

    // `definition`, `references` and `prepareRename` project the same identity:
    // two declarations, three occurrences, one advertised range.
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");
    let position = position_of(UNION_MEMBER_READ, "run", 2);
    let text = file_text(&files, "lib.ets");
    let definitions: Vec<lsp_types::Range> = definitions(&snapshot, &uri, position)
        .iter()
        .map(|location| location.range)
        .collect();
    assert_eq!(
        definitions,
        vec![range_of(text, "run", 0), range_of(text, "run", 1)],
        "the member read's declaration set is both constituents' declarations"
    );
    let references: Vec<lsp_types::Range> = references(&snapshot, &uri, position, true)
        .iter()
        .map(|location| location.range)
        .collect();
    assert_eq!(
        references,
        vec![
            range_of(text, "run", 0),
            range_of(text, "run", 1),
            range_of(text, "run", 2)
        ],
        "and its reference set both declarations and the access"
    );
    let highlighted: Vec<lsp_types::Range> = document_highlight(&snapshot, &uri, position)
        .iter()
        .map(|highlight| highlight.range)
        .collect();
    assert_eq!(
        highlighted,
        vec![
            range_of(text, "run", 0),
            range_of(text, "run", 1),
            range_of(text, "run", 2)
        ],
        "`documentHighlight` projects the same identity as the reference set"
    );
    match prepare_rename(&snapshot, &uri, position) {
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder }) => {
            assert_eq!(
                range,
                range_of(text, "run", 2),
                "the member read advertises the access token it rewrites"
            );
            assert_eq!(
                placeholder, "run",
                "and the placeholder is the member's own spelling"
            );
        }
        other => panic!("the member read must advertise the access it rewrites: {other:?}"),
    }
}

/// **The explicit no-partial-set pin**: a union member read answers the whole
/// constituent set (exactly what the access caret above it answers) **or**
/// refuses — never one constituent's set alone. The two partial answers the
/// collapse used to produce are named and rejected one by one.
#[test]
fn a_union_member_read_never_answers_a_partial_set() {
    let files = [("lib.ets", UNION_MEMBER_READ)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let every = renamed_pairs(&project, "lib.ets", &files, "box", 2);
    let first_only = pairs(&[("lib.ets", 0), ("lib.ets", 2)]);
    let second_only = pairs(&[("lib.ets", 1), ("lib.ets", 2)]);
    assert_eq!(
        every,
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 2)]),
        "the access caret names the whole union"
    );

    // `Ok(None)` (nothing advertised) and `Err(_)` (the readable refusal) are
    // the other allowed outcome; what this test forbids is a silent partial
    // answer, so only the answered case is asserted.
    if let Ok(Some(edit)) = rename(
        &project.snapshot(),
        &project.uri("lib.ets"),
        position_of(UNION_MEMBER_READ, "run", 2),
        NEW_NAME,
    ) {
        let answered = edit_pairs(&edit, &files, "run");
        assert_ne!(
            answered, first_only,
            "the member read must not answer `Box.run`'s set alone — the partial set the \
             first constituent's body used to produce"
        );
        assert_ne!(answered, second_only, "nor `Other.run`'s set alone");
        assert!(
            every.iter().all(|member| answered.contains(member)),
            "the member read answers no strict subset of the union: {answered:?} is \
             missing one of {every:?}"
        );
        assert_eq!(
            answered, every,
            "the member read's set is exactly the access caret's constituent set"
        );
    }
}

/// A same-named **parameter shield** between the declaration and the member
/// read: the shield stays its own symbol, and the member read still answers
/// every constituent rather than the shield the lexical fallback used to pick.
#[test]
fn a_shielded_union_member_read_keeps_the_shield_apart() {
    let files = [("lib.ets", UNION_MEMBER_READ_SHIELDED)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 3),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("lib.ets", 3)]),
        "the member read answers both constituents and the access"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 2),
        pairs(&[("lib.ets", 2)]),
        "the shield is still its own symbol"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 3)]),
        "`Box.run` keeps its declaration and the shared access"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 3),
        UNION_MEMBER_READ_SHIELDED_APPLIED,
        "the applied text renames both members and the access, never the shield"
    );
}

/// A constituent whose `box` type this reader cannot resolve (`box: number`)
/// leaves the member read with no body to carry: it fails closed — the access
/// advertises nothing, and the member's own rename refuses with the readable
/// message — rather than answering `Box.run` alone.
#[test]
fn a_union_member_read_with_an_unreadable_constituent_refuses() {
    let files = [("lib.ets", UNION_MEMBER_READ_UNREADABLE)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let position = position_of(UNION_MEMBER_READ_UNREADABLE, "run", 1);
    assert_eq!(
        prepare_rename(&project.snapshot(), &project.uri("lib.ets"), position),
        None,
        "the member read cannot carry the union and advertises nothing"
    );
    assert_eq!(
        rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position,
            NEW_NAME
        ),
        Ok(None),
        "and answers no rename rather than one constituent's set"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the undecidable member read refuses the member's own rename: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the refusal names the undecidable access: {}",
        message.0
    );
}

/// A constituent that declares no such member makes the union's property
/// non-existent (the reference's `TS2339`): the access belongs to no
/// constituent's set, so both the `box` access and the member read fail closed.
#[test]
fn a_union_member_read_without_the_member_refuses() {
    let files = [("lib.ets", UNION_MEMBER_READ_MISSING)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");
    // The `box` access itself: no constituent carries the property.
    assert_eq!(
        prepare_rename(
            &snapshot,
            &uri,
            position_of(UNION_MEMBER_READ_MISSING, "box", 1)
        ),
        None,
        "the union has no `box`, so its access advertises nothing"
    );
    // The member read below it: no head body resolves, so it advertises
    // nothing either and the member's own rename refuses readably.
    let position = position_of(UNION_MEMBER_READ_MISSING, "run", 1);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        None,
        "the member read of a property that does not exist answers nothing"
    );
    assert_eq!(
        rename(&snapshot, &uri, position, NEW_NAME),
        Ok(None),
        "and answers no rename"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the missing member refuses the member's own rename: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the refusal names the undecidable access: {}",
        message.0
    );
}

/// A **cyclic alias** union result names no enumerable set of bodies: the
/// member read fails closed instead of looping or reading the alias's readable
/// part, and the access advertises nothing.
#[test]
fn a_cyclic_union_member_read_refuses() {
    let files = [("lib.ets", UNION_MEMBER_READ_CYCLE)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");
    let position = position_of(UNION_MEMBER_READ_CYCLE, "run", 1);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        None,
        "the cyclic union carries no member set, so the caret advertises nothing"
    );
    assert_eq!(
        rename(&snapshot, &uri, position, NEW_NAME),
        Ok(None),
        "and answers no rename rather than the readable constituent's set"
    );
    assert_eq!(
        definitions(&snapshot, &uri, position),
        Vec::new(),
        "no declaration is proved for the cyclic member read"
    );
}

/// ****: the union's constituents (and their members) live in another file.
/// The reference answers every constituent across the file boundary, so the
/// caret names both `lib.ets` members and the page's access — `prepareRename`,
/// `definition`, `references` and the applied text all project the same one
/// member per constituent, while the anchor, the union and its helper stay in
/// the page.
#[test]
fn a_cross_file_union_member_read_answers_every_constituent() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB),
        ("page.ets", UNION_MEMBER_READ_PAGE),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    // `run` `Box.run`, `Other.run`, the page's access; `box`
    // `Holder.box`, `OtherHolder.box`, the page's access.
    let every_run = pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]);
    let every_box = pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]);
    // The member read's own caret answers both declarations and the access …
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "run", 0),
        every_run,
        "the cross-file member read answers every constituent's `run`, never an in-file subset"
    );
    // … exactly as the access caret of the `box` read above it does.
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "box", 0),
        every_box,
        "the cross-file access caret answers every constituent's `box`"
    );
    // Each constituent's own declaration caret keeps its own member and the
    // shared access — the reverse direction, proved from `lib.ets`.
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("page.ets", 0)]),
        "`Box.run` keeps its declaration and the cross-file access"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("page.ets", 0)]),
        "`Other.run` keeps its declaration and the cross-file access"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "box", 0),
        pairs(&[("lib.ets", 0), ("page.ets", 0)]),
        "`Holder.box` keeps its declaration and the cross-file access"
    );

    // `definition` and `references` project the same identity across the table.
    let snapshot = project.snapshot();
    let uri = project.uri("page.ets");
    let position = position_of(UNION_MEMBER_READ_PAGE, "run", 0);
    assert_eq!(
        location_pairs(&definitions(&snapshot, &uri, position), &files, "run"),
        pairs(&[("lib.ets", 0), ("lib.ets", 1)]),
        "the cross-file declaration set is both constituents' declarations"
    );
    assert_eq!(
        location_pairs(&references(&snapshot, &uri, position, true), &files, "run"),
        every_run,
        "and its reference set adds the page's access"
    );
    // `documentHighlight` answers its own document: the page's access, since
    // the declarations live in another file.
    let page_text = file_text(&files, "page.ets");
    let highlighted: Vec<lsp_types::Range> = document_highlight(&snapshot, &uri, position)
        .iter()
        .map(|highlight| highlight.range)
        .collect();
    assert_eq!(
        highlighted,
        vec![range_of(page_text, "run", 0)],
        "`documentHighlight` keeps its document scope"
    );
    match prepare_rename(&snapshot, &uri, position) {
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder }) => {
            assert_eq!(
                range,
                range_of(page_text, "run", 0),
                "the member read advertises the page's access token"
            );
            assert_eq!(placeholder, "run", "and the member's own spelling");
        }
        other => panic!("the cross-file member read must advertise its access: {other:?}"),
    }
    // The applied text rewrites both declarations and the page's access.
    assert_eq!(
        applied(&project, "page.ets", &files, "run", 0),
        UNION_MEMBER_READ_CROSS_APPLIED_PAGE,
        "the page's access is renamed"
    );
    assert_eq!(
        applied_in(&project, "page.ets", &files, "run", 0, "lib.ets"),
        UNION_MEMBER_READ_CROSS_APPLIED_LIB,
        "and both constituents' declarations are"
    );
}

/// **The explicit no-partial-set pin for the cross-file union**: the caret
/// answers the whole constituent set — exactly what the same-file union answers
/// — **or** it answers no edit at all, never one constituent's set alone. The
/// two partial answers the in-file guard produced are named and rejected one by
/// one, and the answered case is asserted exactly.
#[test]
fn a_cross_file_union_member_read_never_answers_a_partial_set() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB),
        ("page.ets", UNION_MEMBER_READ_PAGE),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    let every_box = pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]);
    let every_run = pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]);
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "box", 0),
        every_box,
        "the access caret names the whole union"
    );
    // `Ok(Some(edit))` must be the whole set; `Ok(None)` (nothing advertised)
    // and `Err(_)` (the readable refusal) are the other allowed outcomes. What
    // this test forbids is a silent partial answer, named below.
    match rename(
        &project.snapshot(),
        &project.uri("page.ets"),
        position_of(UNION_MEMBER_READ_PAGE, "run", 0),
        NEW_NAME,
    ) {
        Ok(Some(edit)) => {
            let answered = edit_pairs(&edit, &files, "run");
            assert_ne!(
                answered,
                pairs(&[("lib.ets", 0), ("page.ets", 0)]),
                "the member read must not answer `Box.run`'s set alone — the partial set the \
                 first constituent's body used to produce"
            );
            assert_ne!(
                answered,
                pairs(&[("lib.ets", 1), ("page.ets", 0)]),
                "nor `Other.run`'s set alone"
            );
            assert_eq!(
                answered, every_run,
                "the cross-file member read answers exactly the union of every constituent"
            );
        }
        Ok(None) => {}
        Err(error) => {
            let RenameError::IncompleteProject(_) = &error else {
                panic!("an unanswered cross-file member read refuses readably: {error:?}");
            };
        }
    }
}

/// A constituent that declares no such member makes the union's property
/// non-existent (the reference's `TS2339`): the access belongs to no
/// constituent's set, so the page's `box` and `run` carets both fail closed.
///
/// From the declarations the two page tokens part ways, and is why.
/// `Holder.box`'s page access is **proved** to name no member (the union call
/// reader sees the constituent that lacks `box`), so it is excluded and the
/// declaration renames alone — the reference's answer, unchanged. `Box.run`'s
/// page access is a **candidate this layer cannot decide**: its receiver is the
/// composed member read `makeHolder().box`, whose union closure the missing
/// `box` makes refuse, and the caller cannot separate that refusal from a
/// receiver it cannot place at all. The reference still answers the declaration
/// alone; this layer now **refuses** instead (`Err(IncompleteProject)` in every
/// table state), a measured **miss** the rule accepts, because the
/// declaration-alone answer is the silent partial edit of the moment the
/// undecidable token really is a use — and it was never proved not to be.
///
/// `R0-MEMBER-COMPOSED-READ-MISSING-CONSTITUENT`, registered by 's slice A:
/// this is a known **miss**, not a defect, and it is **deliberately not** in
/// 's upgrade surface. measured the reference on this exact fixture
/// (read-only `ts.LanguageService` probe, DevEco 26.0.0.851, `typescript.js`
/// sha256 `9475e93f3904bb0a6a83ec457cbb4926c28d02202bac7b1fb31dbc49af7d56a1`):
/// the declaration caret answers `lib.ets:1+2` **alone**, because the access is
/// a `TS2339` error — covering the missing constituent instead of refusing the
/// composed read would answer the readable constituent's set, a **wrong** edit
/// rather than a miss. The wholesale refusal above is therefore the intended
/// behavior until the union's error-recovery semantics are modelled.
#[test]
fn a_cross_file_union_member_read_without_the_member_refuses() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB_MISSING),
        ("page.ets", UNION_MEMBER_READ_PAGE),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let uri = project.uri("page.ets");
    // The `box` access itself: no constituent set carries it, so the access
    // advertises nothing.
    assert_eq!(
        prepare_rename(
            &snapshot,
            &uri,
            position_of(UNION_MEMBER_READ_PAGE, "box", 0)
        ),
        None,
        "the union has no `box`, so its cross-file access advertises nothing"
    );
    // The member read below it: the head's closure is not provable, so nothing
    // is advertised and no rename is answered — never a partial edit.
    let position = position_of(UNION_MEMBER_READ_PAGE, "run", 0);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        None,
        "the cross-file member read of a missing property advertises nothing"
    );
    assert_eq!(
        rename(&snapshot, &uri, position, NEW_NAME),
        Ok(None),
        "and answers no rename rather than one constituent's set"
    );
    assert_eq!(
        definitions(&snapshot, &uri, position),
        Vec::new(),
        "no declaration is proved for an unprovable closure"
    );
    assert_eq!(
        references(&snapshot, &uri, position, true),
        Vec::new(),
        "and no occurrence set either"
    );
    // From `Holder.box`'s own declaration the page's `box` is **proved** to
    // name no member: `makeHolder()` is a union whose other constituent
    // declares no `box`, which is the reference's `TS2339`, so the token is
    // excluded from the set — the declaration renames alone, exactly as the
    // reference answers. (The proof is the union **call** reader's, not the
    // missing-member skip: this is a token the layer *decided*, which is the
    // contrast that keeps 's refusal from swallowing proved non-members.)
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "box", 0),
        pairs(&[("lib.ets", 0)]),
        "`Holder.box` renames its declaration; the proved `TS2339` access is no reference"
    );
    // From `Box.run`'s own declaration the page's `run` is the **undecidable
    // candidate** refuses on: its receiver is the member read
    // `makeHolder().box`, whose union closure the missing `box` makes refuse,
    // and the caller cannot separate that refusal from a receiver it cannot
    // place at all — so the page's token is neither a use nor a proved
    // non-member. The reference answers the declaration alone (`run`
    // `Box.run`; `findRenameLocations` names the declaration alone), which is a
    // measured **miss** this rule accepts: answering it would be the silent
    // partial edit of the moment the undecidable token is a use. The
    // refusal is the *same* fact the page's own `run` caret reads above.
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("lib.ets"),
            position_of(UNION_MEMBER_READ_LIB_MISSING, "run", 0),
        ),
        None,
        "`Box.run` advertises nothing while its far access is undecidable"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("`Box.run` must refuse rather than rename its declaration alone: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "`Box.run`'s refusal names the undecidable access: {}",
        message.0
    );
}

/// A **cyclic alias** union result (`type A = B | Holder; type B = A`) with
/// cross-file constituents: the head's bodies cannot be enumerated, so the
/// access fails closed instead of looping or answering the readable part.
#[test]
fn a_cross_file_cyclic_union_member_read_refuses() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB_CYCLE),
        ("page.ets", UNION_MEMBER_READ_PAGE_CYCLE),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let uri = project.uri("page.ets");
    let position = position_of(UNION_MEMBER_READ_PAGE_CYCLE, "run", 0);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        None,
        "the cyclic union carries no cross-file member set, so the caret advertises nothing"
    );
    assert_eq!(
        rename(&snapshot, &uri, position, NEW_NAME),
        Ok(None),
        "and answers no rename rather than the readable constituent's set"
    );
    assert_eq!(
        definitions(&snapshot, &uri, position),
        Vec::new(),
        "no declaration is proved for the cyclic cross-file member read"
    );
}

/// The cross-file closure is proven through the constituent's **declarator
/// chain**, bounded by the reader's budget ([`Navigation::EXPRESSION_DEPTH`] is
/// four hops). One hop stays provable and answers both constituents; a chain past
/// the budget leaves the closure unprovable, so the whole member read refuses
/// rather than answering the readable constituent alone. The `box` members
/// themselves stay answerable either way: only the composed member *type* is
/// truncated.
#[test]
fn a_cross_file_union_member_read_past_the_budget_refuses() {
    let short = [
        ("lib.ets", UNION_MEMBER_READ_LIB_CHAIN_SHORT),
        ("page.ets", UNION_MEMBER_READ_PAGE),
    ];
    let short_project = Shape {
        language: language_for("page.ets"),
        files: &short,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&short_project, "page.ets", &short, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]),
        "one declarator hop is inside the budget: both constituents are read"
    );

    let long = [
        ("lib.ets", UNION_MEMBER_READ_LIB_CHAIN_LONG),
        ("page.ets", UNION_MEMBER_READ_PAGE),
    ];
    let long_project = Shape {
        language: language_for("page.ets"),
        files: &long,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = long_project.snapshot();
    let uri = long_project.uri("page.ets");
    let position = position_of(UNION_MEMBER_READ_PAGE, "run", 0);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        None,
        "a chain past the budget leaves the closure unprovable, so nothing is advertised"
    );
    assert_eq!(
        rename(&snapshot, &uri, position, NEW_NAME),
        Ok(None),
        "and no rename is answered — never the readable constituent's set"
    );
    assert_eq!(
        renamed_pairs(&long_project, "page.ets", &long, "box", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]),
        "the `box` members themselves are still answerable on both constituents"
    );
}

/// A same-named **parameter shield** on the page: the shield is its own symbol,
/// and the cross-file access still joins both constituents' member sets rather
/// than the local the lexical fallback used to pick.
#[test]
fn a_shielded_cross_file_union_member_read_keeps_the_shield_apart() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB),
        ("page.ets", UNION_MEMBER_READ_PAGE_SHIELDED),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    // `run` the parameter, the access, its use; `box` the
    // parameter, the access, its use.
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "run", 1),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 1)]),
        "the cross-file access joins both constituents, not the shield"
    );
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "run", 0),
        pairs(&[("page.ets", 0), ("page.ets", 2)]),
        "the shield is still its own symbol"
    );
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "box", 1),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 1)]),
        "`box`'s cross-file access joins both constituents too"
    );
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "box", 0),
        pairs(&[("page.ets", 0), ("page.ets", 2)]),
        "and `box`'s own shield keeps its own set"
    );
}

/// The union whose constituents are declared in **two different files**
/// (`holder.ets` / `other.ets`): the reference answers all three sets, and each
/// constituent's own declaration caret keeps its own member plus the access the
/// union shares.
#[test]
fn a_union_split_across_two_files_answers_every_constituent() {
    let files = [
        ("holder.ets", UNION_MEMBER_READ_SPLIT_HOLDER),
        ("other.ets", UNION_MEMBER_READ_SPLIT_OTHER),
        ("page.ets", UNION_MEMBER_READ_SPLIT_PAGE),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "holder.ets", "other.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "run", 0),
        pairs(&[("holder.ets", 0), ("other.ets", 0), ("page.ets", 0)]),
        "the access caret names the member of every file's constituent"
    );
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "box", 0),
        pairs(&[("holder.ets", 0), ("other.ets", 0), ("page.ets", 0)]),
        "and so does the `box` access above it"
    );
    assert_eq!(
        renamed_pairs(&project, "holder.ets", &files, "run", 0),
        pairs(&[("holder.ets", 0), ("page.ets", 0)]),
        "`Box.run` keeps its declaration and the shared access"
    );
    assert_eq!(
        renamed_pairs(&project, "other.ets", &files, "run", 0),
        pairs(&[("other.ets", 0), ("page.ets", 0)]),
        "`Other.run` keeps its declaration and the shared access"
    );
}

/// The **value-export reachability** gate's two halves, on one union fixture
/// When the constituents' module exports the **factory**
/// (`export function makeHolder(): Holder | OtherHolder`), `makeHolder` reaches
/// the body that declares `box` without naming it — and the occurrence scan
/// reads that route back, because the page's `makeHolder().box` resolves the
/// callee through its import binding to the very declaration the export row
/// sources and then reads its result with the shared cross-file reader. So the
/// route is the **file table's** question, not a shape refusal: the complete
/// table answers the `box` access in full, and only the unproven table refuses
/// it (with the table's own message). The composed member read `run` was already
/// answered in full.
///
/// The contrast is the *same* fixture with a **value binding** instead of the
/// factory (`export const holder: Holder | OtherHolder = …`): the page reaches
/// `box` through a name the receiver proof cannot follow to a body, so no table
/// state enumerates the spelling and the shape-level refusal stands. That pair
/// is the double-sided constraint asks for: relaxing the call-result route
/// must not release the binding route, and the answered set must be the whole
/// constituent set rather than a subset of it.
#[test]
fn an_exported_factory_answers_the_cross_file_access_it_can_enumerate() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB_FACTORY),
        ("page.ets", UNION_MEMBER_READ_PAGE_IMPORTED),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]),
        "the composed member read is answered: its declaring bodies are not the factory's result"
    );
    // the `box` access above it is answered from the *constituents'* own
    // declaration carets, exactly as the union reader places them — the whole
    // set, never the first constituent alone.
    assert_eq!(
        renamed_pairs(&project, "page.ets", &files, "box", 0),
        pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]),
        "the exported factory's call result is enumerable, so the `box` access is answered"
    );
    for (member, occurrence) in [("run", 0), ("box", 0)] {
        let caret = position_of(UNION_MEMBER_READ_PAGE_IMPORTED, member, occurrence);
        assert!(
            prepare_rename(&project.snapshot(), &project.uri("page.ets"), caret).is_some(),
            "`{member}`'s access must be advertised on the complete table"
        );
    }
    // The applied text is the point of the answer: both `lib.ets` declarations
    // and the page's access are rewritten, so no constituent is left stale.
    assert_eq!(
        applied_in(&project, "page.ets", &files, "box", 0, "lib.ets"),
        UNION_MEMBER_READ_LIB_FACTORY.replace("box", "renamed"),
        "the applied declaring file renames both constituents' `box`"
    );
    assert_eq!(
        applied_in(&project, "page.ets", &files, "box", 0, "page.ets"),
        UNION_MEMBER_READ_PAGE_IMPORTED.replace("box", "renamed"),
        "and the applied page renames its own access"
    );

    // The double-sided half: the **same** module also publishes a value of the
    // member's owning body (`export const held: Holder = new Holder()`), written
    // *after* the factory row. The value binding's far spelling
    // (`import { held } from '../lib'; held.box`) is one no table state can
    // enumerate, so the route must keep the shape-level refusal — in **both**
    // table states — however enumerable the factory's route is. The refusal is
    // found by scanning every proving row, so the answer does not depend on
    // which row the file writes first.
    let shadowed_lib =
        format!("{UNION_MEMBER_READ_LIB_FACTORY}export const held: Holder = new Holder();\n");
    let shadowed_files = [
        ("lib.ets", shadowed_lib.as_str()),
        ("page.ets", UNION_MEMBER_READ_PAGE_IMPORTED),
    ];
    for preload in [false, true] {
        let shadowed = Shape {
            language: language_for("page.ets"),
            files: &shadowed_files,
            open: &["page.ets", "lib.ets"],
            preload,
        }
        .build();
        if preload {
            assert_eq!(
                renamed_pairs(&shadowed, "page.ets", &shadowed_files, "run", 0),
                pairs(&[("lib.ets", 0), ("lib.ets", 1), ("page.ets", 0)]),
                "`run` is still reached through each constituent's own `Box`/`Other` body"
            );
        }
        assert_eq!(
            prepare_rename(
                &shadowed.snapshot(),
                &shadowed.uri("page.ets"),
                position_of(UNION_MEMBER_READ_PAGE_IMPORTED, "box", 0),
            ),
            None,
            "[preload={preload}] a value binding's route is refused whatever the table"
        );
        let error = refused(&shadowed, "page.ets", &shadowed_files, "box", 0);
        let RenameError::IncompleteProject(message) = &error else {
            panic!("the exported value binding refuses the access with its own message: {error:?}");
        };
        assert!(
            message.0.contains(
                "the declaring module exports 'held', which gives an importer a way to reach the \
                 type body"
            ),
            "[preload={preload}] the refusal names the value binding whose far spelling is not \
             enumerable, not the factory's row: {}",
            message.0
        );
    }
}

/// The `box`/`run` access the test above answers needs the **table**: on the
/// unproven snapshot the same caret is refused with the table's own message, so
/// the answer above is a complete-table answer and not a shape that always
/// answered. This is the half that keeps the relaxation from becoming a partial
/// `WorkspaceEdit` when the closed files are not published.
#[test]
fn an_exported_factory_refuses_the_access_until_the_table_is_complete() {
    let files = [
        ("lib.ets", UNION_MEMBER_READ_LIB_FACTORY),
        ("page.ets", UNION_MEMBER_READ_PAGE_IMPORTED),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: false,
    }
    .build();
    assert!(!project.snapshot().project_inputs_complete());
    assert_eq!(
        prepare_rename(
            &project.snapshot(),
            &project.uri("page.ets"),
            position_of(UNION_MEMBER_READ_PAGE_IMPORTED, "box", 0),
        ),
        None,
        "the unproven table advertises nothing"
    );
    let error = refused(&project, "page.ets", &files, "box", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the unproven table refuses the access: {error:?}");
    };
    assert!(
        message.0.contains("project file table is incomplete"),
        "and the refusal is the table's own, not the value-export shape's: {}",
        message.0
    );
}

/// A union that **repeats** a constituent answers each token once: the two
/// reads of `Holder` contribute one member each, and the occurrence pipeline
/// deduplicates them rather than editing the same span twice.
#[test]
fn a_union_member_read_answers_each_occurrence_once() {
    let files = [("lib.ets", UNION_MEMBER_READ_REPEATED)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let expected = pairs(&[("lib.ets", 0), ("lib.ets", 1)]);
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        expected,
        "the repeated constituent answers its declaration and the access once"
    );
    let text = file_text(&files, "lib.ets");
    let ranges = renamed_ranges(&project, "lib.ets", &files, "run", 1);
    assert_eq!(
        ranges,
        vec![range_of(text, "run", 0), range_of(text, "run", 1)],
        "no span is rewritten twice"
    );
}

/// A member whose **own declared type** is a union (`box: Box | Other`): the
/// member read has no single body to carry for the member's value either, so it
/// fails closed with the readable reason rather than answering the first
/// constituent's `run`. The union receiver of is the shape above; this pin
/// keeps the adjacent union — the member's own annotation — on the same
/// fail-closed side of the line.
#[test]
fn a_member_whose_own_type_is_a_union_reads_closed() {
    const TEXT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nclass Holder {\n  box: Box | Other = new Box();\n}\nfunction makeHolder(): Holder { return new Holder(); }\nconst a = makeHolder().box.run();\n";
    let files = [("lib.ets", TEXT)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");
    let position = position_of(TEXT, "run", 2);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        None,
        "a union-typed member read advertises nothing"
    );
    assert_eq!(
        rename(&snapshot, &uri, position, NEW_NAME),
        Ok(None),
        "and answers no rename rather than one constituent's `run`"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the union-typed member read refuses the member's own rename: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the refusal names the undecidable access: {}",
        message.0
    );
}
// ------------------------------ the declarator alias value flow

/// 's shape: the declaring module publishes a **factory** whose result
/// carries the member's body (`Holder.box: Box`, `makeHolder(): Holder`), and
/// the far page aliases that factory into a local before calling it
/// (`const f = makeHolder; f().box.run()`). The alias is a **declarator value
/// flow**: the declarator's value *is* the declaration its initializer names, so
/// a call of the alias produces that declaration's result.
///
/// Before the type-body axis stopped at the declarator's own initializer —
/// `initializer_function_like_result_type_body_identity` reads a function-like
/// *expression*, never a name — so the page's `run` was a spelling of the member
/// that **nothing proved and nothing excluded**, and refused the whole
/// rename. The axis now follows the alias for one hop through the same
/// "name → declaration" facts every other receiver reader uses
/// (`R0-MEMBER-RECEIVER-TYPE-INFERENCE`), so both sides answer the reference's
/// **whole set**.
///
/// # Reference (DevEco 26.0.0.851, read-only `ts.LanguageService` probe)
///
/// Identity: compilerVersion 4.9.5, `typescript.js` sha256
/// `9475e93f3904bb0a6a83ec457cbb4926c28d02202bac7b1fb31dbc49af7d56a1`, one
/// program per case, `getScriptKind -> ScriptKind.ETS`, `getRenameInfo` +
/// `findRenameLocations`, a `resolveModuleNames` hook so `./lib` resolves.
/// Locations are `file:line+char`, both zero-based — the vocabulary the refusal
/// messages use. The probe is kept outside the repository
/// in an isolated reference checkout and never writes.
///
/// ```text
/// case                                    reference            this layer
/// alias, declaration caret                lib:1+2, page:2+8    same (upgraded)
/// alias, access caret                     lib:1+2, page:2+8    same (upgraded)
/// `import * as ns` alias                  lib:1+2, page:2+8    same (upgraded)
/// three files (direct + alias)            lib:1+2, p1:1+20,
///                                         p2:2+8               same
/// re-export barrel                        lib:1+2, page:2+8    same
/// alias of a shadowing parameter          lib:1+2              refusal (safe miss)
/// alias of an unbound generic             lib:1+2              refusal (safe miss)
/// alias chain past the expression budget  lib:1+2, page:5+9    refusal (safe miss)
/// destructuring over `f().box` (alias
///   and the direct-call control)          lib:1+2, page:2+8    refusal (safe miss,
///                                                              destructured-source arm)
/// `makeHolder(): Box` literal alias       lib:1+2              refusal (safe miss)
/// ```
///
/// "Safe miss" is the direction the R0 rule accepts: the reference answers the
/// declaring file alone, so refusing is never a stale spelling — whereas the
/// upgrade's rows are answered in full, exactly as the reference answers them.
/// The two **other** registered misses are measured in the same probe run and
/// keep their own pins: the union missing a constituent (`lib:1+2` alone — the
/// access is a `TS2339` error, so answering the readable constituent's set would
/// be *wrong*, not merely incomplete) and the shadowed composite value
/// (`lib:1+2` alone, pinned in `member_value_export_safety`).
const ALIAS_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport function makeHolder(): Holder {\n  return new Holder();\n}\n";

const ALIAS_PAGE: &str =
    "import { makeHolder } from './lib';\nconst f = makeHolder;\nf().box.run();\n";

const ALIAS_LIB_APPLIED: &str = "export class Box {\n  renamed(): void {}\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport function makeHolder(): Holder {\n  return new Holder();\n}\n";

const ALIAS_PAGE_APPLIED: &str =
    "import { makeHolder } from './lib';\nconst f = makeHolder;\nf().box.renamed();\n";

/// `import * as ns`: the whole-module alias is read as a **namespace**, so
/// `ns.makeHolder` resolves through the namespace-member reader rather than the
/// import binding — the same declaration, and the same whole set, either way.
const ALIAS_NAMESPACE_PAGE: &str =
    "import * as ns from './lib';\nconst f = ns.makeHolder;\nf().box.run();\n";

/// The alias named through a **shadowing binding**: `const f = makeHolder` reads
/// the *parameter*, not the import, and a parameter proves no result — so the
/// far spelling stays undecidable and the whole rename refuses.
const ALIAS_SHADOWED_PAGE: &str = "import { makeHolder } from './lib';\nfunction g(makeHolder) {\n  const f = makeHolder;\n  f().box.run();\n}\n";

/// An **unbound generic** factory (`makeHolder<T>(): T`): its result is the type
/// parameter, which this layer names no body for, so the alias proves nothing
/// and the failure path stays closed.
const ALIAS_GENERIC_LIB: &str = "export class Box {\n  run(): void {}\n}\nexport function makeHolder<T>(): T {\n  return null as T;\n}\n";

const ALIAS_GENERIC_PAGE: &str =
    "import { makeHolder } from './lib';\nconst f = makeHolder;\nf().box.run();\n";

/// The issue's own listing, verbatim: the factory's result **is** the member's
/// body (`makeHolder(): Box`), so the alias proves the page's `box` names no
/// member at all (`TS2339`). The reference answers the declaring file alone, and
/// this layer still refuses rather than answer that declaring-file set while an
/// undecidable spelling sits beside it: the pin is that neither side answers a
/// partial edit.
const LITERAL_LIB: &str = "export class Box {\n  run() {}\n}\nexport function makeHolder(): Box {\n  return new Box();\n}\n";

const LITERAL_PAGE: &str =
    "import { makeHolder } from './lib';\nconst f = makeHolder;\nf().box.run();\n";

/// A far receiver whose type is a **cyclic alias** (`type A = B; type B = A`):
/// the receiver proof cannot close it, so `c.run()` is an unprovable candidate
/// like the untyped one.
const CYCLE_PAGE: &str = "import { makeHolder } from './lib';\ntype A = B;\ntype B = A;\ndeclare const c: A;\nc.run();\n";

/// The sentence asserted for one fixture that still proves nothing: from
/// `lib.ets`'s `run` declaration the answer is either the **whole** set (`whole`,
/// the reference's answer) or the refusal, and never one of the **historical
/// partial sets** (`partials`), each asserted one by one. `prepareRename` agrees
/// with whichever answer `rename` gives.
fn assert_proves_nothing_never_partial(
    id: &str,
    files: &[(&str, &str)],
    open: &[&str],
    whole: &[(&str, usize)],
    partials: &[&[(&str, usize)]],
) {
    let project = Shape {
        language: language_for("lib.ets"),
        files,
        open,
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let position = position_of(file_text(files, "lib.ets"), "run", 0);
    let uri = project.uri("lib.ets");
    let prepared = prepare_rename(&snapshot, &uri, position);
    match rename(&snapshot, &uri, position, NEW_NAME) {
        Ok(Some(edit)) => {
            assert!(
                prepared.is_some(),
                "[{id}] prepareRename must advertise the edit rename answers"
            );
            let answered = edit_pairs(&edit, files, "run");
            for (index, partial) in partials.iter().enumerate() {
                assert_ne!(
                    answered,
                    pairs(partial),
                    "[{id}] partial set #{index} answered: the far spelling keeps the old name"
                );
            }
            assert_eq!(
                answered,
                pairs(whole),
                "[{id}] an answered set is the whole set, never a subset of it"
            );
        }
        Ok(None) => panic!("[{id}] the anchor must resolve"),
        Err(RenameError::IncompleteProject(message)) => {
            assert_eq!(
                prepared, None,
                "[{id}] prepareRename must agree with the refusal"
            );
            assert!(
                message.0.contains("cannot be resolved to this member"),
                "[{id}] the refusal is the member's own shape-level one, not the table's: {}",
                message.0
            );
        }
        Err(other) => panic!("[{id}] unexpected refusal: {other:?}"),
    }
}

/// The **declarator alias** answer, both sides and both files: from the
/// declaration-side caret the edit set is exactly the declaring member and the
/// page's access (the reference's `lib.ets:1+2` + `page.ets:2+8`), from the
/// page's own access caret the same two, and the applied text rewrites both.
///
/// The two historical partial sets — the declaring file alone, and the page
/// alone — are rejected by name, so the upgrade can never regress into the
/// partial edit forbids.
#[test]
fn a_declarator_alias_far_spelling_answers_the_whole_set() {
    let files = [("lib.ets", ALIAS_LIB), ("page.ets", ALIAS_PAGE)];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    assert_provable_far_spelling(
        "declarator alias",
        &files,
        &["lib.ets", "page.ets"],
        whole,
        Some(whole),
    );
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    assert_eq!(
        prepare_rename(
            &snapshot,
            &project.uri("lib.ets"),
            position_of(ALIAS_LIB, "run", 0)
        ),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(ALIAS_LIB, "run", 0),
            placeholder: "run".to_string(),
        }),
        "the declaration advertises the rename the whole set makes safe"
    );
    assert_eq!(
        prepare_rename(
            &snapshot,
            &project.uri("page.ets"),
            position_of(ALIAS_PAGE, "run", 0)
        ),
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(ALIAS_PAGE, "run", 0),
            placeholder: "run".to_string(),
        }),
        "and so does the alias's own access"
    );
    assert_eq!(
        applied(&project, "lib.ets", &files, "run", 0),
        ALIAS_LIB_APPLIED,
        "the declaring member is rewritten"
    );
    assert_eq!(
        applied_in(&project, "lib.ets", &files, "run", 0, "page.ets"),
        ALIAS_PAGE_APPLIED,
        "and so is the alias's far spelling, in the same edit"
    );
    assert_ne!(
        pairs(&[("lib.ets", 0)]),
        pairs(whole),
        "the declaring file alone is the partial set  refuses"
    );
    assert_ne!(
        pairs(&[("page.ets", 0)]),
        pairs(whole),
        "and so is the page alone"
    );
}

/// The `import * as ns` spelling of the same alias: the qualified initializer
/// resolves through the namespace-member reader, so the answer is the same whole
/// set, and the members' own declarations are reached exactly once.
#[test]
fn a_namespace_qualified_declarator_alias_answers_the_whole_set() {
    let files = [("lib.ets", ALIAS_LIB), ("page.ets", ALIAS_NAMESPACE_PAGE)];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    assert_provable_far_spelling(
        "namespace-qualified alias",
        &files,
        &["lib.ets", "page.ets"],
        whole,
        Some(whole),
    );
}

/// Two exported factories whose results have **different `run` members**
/// (`Box.run`, `OtherBox.run`), for the boundary pins below: a hop that reads
/// past its own declarator would prove the page's access as the *other*
/// member's — excluding it from `Box.run`'s set and adding it to `OtherBox`'s.
const TWO_FACTORY_LIB: &str = concat!(
    "export class Box {\n",
    "  run(): void {}\n",
    "}\n",
    "export class OtherBox {\n",
    "  run(): void {}\n",
    "}\n",
    "export class Holder {\n",
    "  box: Box = new Box();\n",
    "}\n",
    "export class Other {\n",
    "  box: OtherBox = new OtherBox();\n",
    "}\n",
    "export function makeHolder(): Holder {\n",
    "  return new Holder();\n",
    "}\n",
    "export function makeOther(): Other {\n",
    "  return new Other();\n",
    "}\n",
);

/// The **ASI-terminated** alias: `const f = makeHolder` has no `;`, so the
/// declaration ends at the line break and the next statement begins on the
/// following line. The lexer emits no newline token, which is exactly why the
/// hop must not read the initializer's *end* forwards.
const ASI_PAGE: &str = concat!(
    "import { makeHolder, makeOther } from './lib';\n",
    "const f = makeHolder\n",
    "const g = makeOther;\n",
    "f().box.run();\n",
);

/// The same ASI alias with a **comment** between the initializer and the line
/// break: comments are not tokens, so the boundary is just as unproven.
const COMMENT_ASI_PAGE: &str = concat!(
    "import { makeHolder, makeOther } from './lib';\n",
    "const f = makeHolder /* keep this alias */\n",
    "const g = makeOther;\n",
    "f().box.run();\n",
);

/// Two adjacent aliases pointing at **different declarations**, and each one
/// used: `f` is ASI-terminated and `g` is not.
const ADJACENT_PAGE: &str = concat!(
    "import { makeHolder, makeOther } from './lib';\n",
    "const f = makeHolder\n",
    "const g = makeOther;\n",
    "f().box.run();\n",
    "g().box.run();\n",
);

/// The control form: the same two aliases with **explicit semicolons**, so the
/// boundary is proven and each member keeps its own access.
const SEMICOLON_PAGE: &str = concat!(
    "import { makeHolder, makeOther } from './lib';\n",
    "const f = makeHolder;\n",
    "const g = makeOther;\n",
    "f().box.run();\n",
    "g().box.run();\n",
);

/// A **file-final** alias: the initializer is the last token of its file and no
/// `;` follows. EOF is an explicit boundary, so this legal form still answers
/// the whole set — the control that the forward-boundary rule does not reject
/// it.
const EOF_PAGE: &str =
    "import { makeHolder } from './lib';\nconst use = f().box.run();\nconst f = makeHolder";

/// An **ASI-terminated alias** (`const f = makeHolder`, no `;`) must not read
/// the next statement's `makeOther`. The line break is legal ETS, but it is
/// **not a token**: `expression_end` would run through `const g = makeOther`
/// to the next `;`, resolve `f` as `makeOther`, prove the page's `run` as
/// `OtherBox.run`, and therefore answer `Box.run`'s declaration **alone**
/// (`{lib#0}` — the partial edit forbids) while answering the page's
/// access as the **other** member. The hop reads the initializer forward and
/// requires an explicit terminator, so this shape fails closed: the
/// declaration-side answer is either the exact whole set or the wholesale
/// refusal (never a partial), and the access side never names `OtherBox.run`.
#[test]
fn an_asi_terminated_declarator_alias_never_answers_a_partial_or_foreign_member() {
    let files = [("lib.ets", TWO_FACTORY_LIB), ("page.ets", ASI_PAGE)];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    let partials: &[&[(&str, usize)]] = &[&[("lib.ets", 0)], &[("page.ets", 0)]];
    assert_proves_nothing_never_partial(
        "ASI-terminated alias",
        &files,
        &["lib.ets", "page.ets"],
        whole,
        partials,
    );
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let page_uri = project.uri("page.ets");
    let access = position_of(ASI_PAGE, "run", 0);
    let prepared = prepare_rename(&snapshot, &page_uri, access);
    match rename(&snapshot, &page_uri, access, NEW_NAME) {
        Ok(None) => assert_eq!(prepared, None, "a refused access advertises nothing"),
        Ok(Some(edit)) => {
            assert!(prepared.is_some(), "an answered access advertises itself");
            let answered = edit_pairs(&edit, &files, "run");
            assert!(
                !answered.contains(&("lib.ets".to_string(), 1)),
                "the access side must never be attributed to OtherBox.run: {answered:?}"
            );
            assert_eq!(
                answered,
                pairs(whole),
                "an answered access is the Box.run whole set, never the next statement's member"
            );
        }
        Err(RenameError::IncompleteProject(message)) => {
            assert_eq!(
                prepared, None,
                "the access refusal is the shape-level one and advertises nothing"
            );
            assert!(
                message.0.contains("cannot be resolved to this member"),
                "the refusal names the undecidable access: {}",
                message.0
            );
        }
        Err(other) => panic!("unexpected access refusal: {other:?}"),
    }
}

/// The **comment** form of the same boundary: `const f = makeHolder /* c */`
/// then a line break. A comment is not a token, so it cannot stand in for the
/// missing terminator; the alias hop still fails closed and the answer is the
/// whole set or the wholesale refusal, never `{lib#0}` and never `OtherBox.run`.
#[test]
fn a_comment_before_the_line_break_never_ends_the_alias_early() {
    let files = [("lib.ets", TWO_FACTORY_LIB), ("page.ets", COMMENT_ASI_PAGE)];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    let partials: &[&[(&str, usize)]] = &[&[("lib.ets", 0)], &[("page.ets", 0)]];
    assert_proves_nothing_never_partial(
        "comment before the line break",
        &files,
        &["lib.ets", "page.ets"],
        whole,
        partials,
    );
}

/// Two **adjacent aliases** to different declarations must not share targets:
/// `f` (ASI-terminated) names `makeHolder`, `g` names `makeOther`. `Box.run`'s
/// answer is the whole set or a refusal (never `{lib#0}`), and `Other.run`'s
/// answer is **its own** whole set (the declaration plus `g`'s page access) or
/// a refusal — never `f`'s page access, which belongs to `Box.run`.
#[test]
fn adjacent_declarator_aliases_never_cross_into_each_others_members() {
    let files = [("lib.ets", TWO_FACTORY_LIB), ("page.ets", ADJACENT_PAGE)];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    let partials: &[&[(&str, usize)]] = &[&[("lib.ets", 0)], &[("page.ets", 0)]];
    assert_proves_nothing_never_partial(
        "adjacent aliases: Box.run",
        &files,
        &["lib.ets", "page.ets"],
        whole,
        partials,
    );
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    let lib_uri = project.uri("lib.ets");
    let other = position_of(TWO_FACTORY_LIB, "run", 1);
    match rename(&snapshot, &lib_uri, other, NEW_NAME) {
        Ok(Some(edit)) => {
            let answered = edit_pairs(&edit, &files, "run");
            assert!(
                !answered.contains(&("page.ets".to_string(), 0)),
                "the ASI alias's access must stay with Box.run, not OtherBox.run: {answered:?}"
            );
            assert_eq!(
                answered,
                pairs(&[("lib.ets", 1), ("page.ets", 1)]),
                "Other.run answers its own declaration and its own access"
            );
        }
        Ok(None) => panic!("the Other.run anchor must resolve"),
        Err(RenameError::IncompleteProject(message)) => assert!(
            message.0.contains("cannot be resolved to this member"),
            "a refusal is the shape-level one: {}",
            message.0
        ),
        Err(other) => panic!("unexpected refusal: {other:?}"),
    }
}

/// The **semicolon control**: explicit terminators make both aliases provable,
/// so the fix must not over-reject the normal form — `Box.run` answers exactly
/// `{lib#0, page#0}` and `Other.run` exactly `{lib#1, page#1}`, with no member
/// crossing into the other's access.
#[test]
fn semicolon_terminated_adjacent_aliases_still_answer_their_own_whole_sets() {
    let files = [("lib.ets", TWO_FACTORY_LIB), ("page.ets", SEMICOLON_PAGE)];
    let project = Shape {
        language: language_for("lib.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 0),
        pairs(&[("lib.ets", 0), ("page.ets", 0)]),
        "the explicitly terminated alias still answers the Box.run whole set"
    );
    assert_eq!(
        renamed_pairs(&project, "lib.ets", &files, "run", 1),
        pairs(&[("lib.ets", 1), ("page.ets", 1)]),
        "and Other.run keeps its own member's access, not the Box alias's"
    );
}

/// A **file-final** alias needs no `;`: EOF is an explicit boundary, so the
/// alias at the end of its file is still followed and the far spelling answers
/// the whole set. This is the control that the forward-boundary rule accepts a
/// legal shape rather than refusing every unterminated declarator.
#[test]
fn a_file_final_declarator_alias_without_a_semicolon_answers_the_whole_set() {
    let files = [("lib.ets", ALIAS_LIB), ("page.ets", EOF_PAGE)];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    assert_provable_far_spelling(
        "file-final alias",
        &files,
        &["lib.ets", "page.ets"],
        whole,
        Some(whole),
    );
}

/// The failure path beside the upgrade: an alias that names a **shadowing
/// binding** proves nothing, so the declaration-side rename still refuses in
/// every table state, the access caret advertises nothing, and the refusal names
/// the undecidable access rather than the table.
#[test]
fn a_declarator_alias_of_a_shadowing_binding_still_refuses() {
    let files = [("lib.ets", ALIAS_LIB), ("page.ets", ALIAS_SHADOWED_PAGE)];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    assert_eq!(
        prepare_rename(
            &snapshot,
            &project.uri("page.ets"),
            position_of(ALIAS_SHADOWED_PAGE, "run", 0)
        ),
        None,
        "the parameter's alias proves no receiver, so nothing is advertised"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the shadowed alias refuses the member's rename: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the refusal names the undecidable far access: {}",
        message.0
    );
}

/// The generic failure path: `makeHolder<T>(): T` proves a type parameter, which
/// names no body, so the alias is no proof and the rename stays closed.
#[test]
fn an_unbound_generic_declarator_alias_still_refuses() {
    let files = [
        ("lib.ets", ALIAS_GENERIC_LIB),
        ("page.ets", ALIAS_GENERIC_PAGE),
    ];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["lib.ets", "page.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    assert_eq!(
        prepare_rename(
            &snapshot,
            &project.uri("page.ets"),
            position_of(ALIAS_GENERIC_PAGE, "run", 0)
        ),
        None,
        "an unbound type parameter proves no receiver"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the unbound generic alias refuses the member's rename: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the refusal names the undecidable far access: {}",
        message.0
    );
}

/// A **reassignable** alias is not followed: `let f = makeHolder` may call a
/// declaration other than the one its initializer names (`f = makeOther`), and
/// this axis models no assignment flow, so proving the initializer's result
/// would rename a token the reference does not — a **wrong** edit rather than a
/// miss. Both the reassigned fixture and the never-reassigned `let` therefore
/// keep the shape-level refusal.
///
/// REFERENCE (same probe): the reassigned fixture answers `lib:1+2` alone from
/// `Box.run`'s caret and `lib:4+2` alone from `Other.run`'s — the page's
/// `f().run()` is neither member's use. The never-reassigned `let` is a
/// measured **miss** (the reference answers `lib:1+2` + `page:2+8`), accepted
/// because the binding's mutability is what would have to be proven.
#[test]
fn a_reassignable_declarator_alias_still_refuses() {
    const LIB: &str = concat!(
        "export class Box {\n",
        "  run(): void {}\n",
        "}\n",
        "export class Other {\n",
        "  run(): void {}\n",
        "}\n",
        "export class Holder {\n",
        "  box: Box = new Box();\n",
        "}\n",
        "export function makeHolder(): Holder {\n",
        "  return new Holder();\n",
        "}\n",
        "export function makeOther(): Other {\n",
        "  return new Other();\n",
        "}\n",
    );
    const REASSIGNED: &str = concat!(
        "import { makeHolder, makeOther } from '../lib';\n",
        "let f = makeHolder;\n",
        "f = makeOther;\n",
        "f().run();\n",
    );
    const NEVER_REASSIGNED: &str = concat!(
        "import { makeHolder } from '../lib';\n",
        "let f = makeHolder;\n",
        "f().box.run();\n",
    );
    for (id, page, caret) in [
        ("reassigned to another factory", REASSIGNED, 0usize),
        ("reassigned, the other member's caret", REASSIGNED, 1),
        ("`let` never reassigned", NEVER_REASSIGNED, 0),
    ] {
        let files = [("lib.ets", LIB), ("page.ets", page)];
        let project = Shape {
            language: language_for("page.ets"),
            files: &files,
            open: &["lib.ets", "page.ets"],
            preload: true,
        }
        .build();
        let error = refused(&project, "lib.ets", &files, "run", caret);
        let RenameError::IncompleteProject(message) = &error else {
            panic!("[{id}] a reassignable alias proves nothing: {error:?}");
        };
        assert!(
            message.0.contains("cannot be resolved to this member"),
            "[{id}] the refusal names the undecidable far access: {}",
            message.0
        );
    }
}

/// The issue's literal listing answered **without a partial edit on either
/// side**: `makeHolder(): Box` makes the page's `box` an error access
/// (`TS2339`), so the alias proves no `box`/`run` body and the declaration-side
/// rename refuses rather than answer the declaring file alone.
#[test]
fn the_issue_listing_never_answers_a_partial_edit_on_either_side() {
    let files = [("lib.ets", LITERAL_LIB), ("page.ets", LITERAL_PAGE)];
    let project = Shape {
        language: language_for("page.ets"),
        files: &files,
        open: &["page.ets", "lib.ets"],
        preload: true,
    }
    .build();
    let snapshot = project.snapshot();
    assert_eq!(
        rename(
            &snapshot,
            &project.uri("page.ets"),
            position_of(LITERAL_PAGE, "run", 0),
            NEW_NAME
        ),
        Ok(None),
        "the erroneous access answers nothing"
    );
    let error = refused(&project, "lib.ets", &files, "run", 0);
    let RenameError::IncompleteProject(message) = &error else {
        panic!("the exported factory refuses the member's rename: {error:?}");
    };
    assert!(
        message.0.contains("cannot be resolved to this member"),
        "the unprovable far spelling owns the refusal, not a value-export shape: {}",
        message.0
    );
    assert_eq!(
        prepare_rename(
            &snapshot,
            &project.uri("lib.ets"),
            position_of(LITERAL_LIB, "run", 0)
        ),
        None,
        "and no edit is advertised"
    );
}

/// Every **declarator-alias** spelling of the far member whose **source** this
/// layer reads, one row each, answered in full: a third file beside a provable
/// one, an aliased import (`import { makeHolder as mh }`) and a re-export
/// barrel. Each row asserts the reference's whole set exactly and rejects the
/// two partial pairs by name, so no row can silently answer a subset.
///
/// The **destructuring** spelling of the same alias is *not* a row: its source
/// reader ([`Navigation::destructured_source_is_type_body`]) refuses a member
/// read whose head is a call (`f().box`) whether or not the alias is provable —
/// [`a_destructured_spelling_over_a_value_flow_read_still_refuses`] pins that
/// with a direct-call control, so the boundary is the destructured-source arm
/// and not this alias hop.
#[test]
fn every_declarator_alias_spelling_answers_the_whole_set() {
    const THREE_P1: &str = "import { Box } from './lib';\nconst a = new Box().run();\n";
    const THREE_P2: &str =
        "import { makeHolder } from './lib';\nconst f = makeHolder;\nf().box.run();\n";
    const ALIASED: &str =
        "import { makeHolder as mh } from './lib';\nconst f = mh;\nf().box.run();\n";
    const BARREL: &str = "export { makeHolder } from './lib';\n";
    const BARREL_PAGE: &str =
        "import { makeHolder } from './barrel';\nconst f = makeHolder;\nf().box.run();\n";
    let holder_whole = &[("lib.ets", 0), ("page.ets", 0)];
    assert_provable_far_spelling(
        "three files, one provable",
        &[
            ("lib.ets", ALIAS_LIB),
            ("p1.ets", THREE_P1),
            ("p2.ets", THREE_P2),
        ],
        &["lib.ets", "p1.ets", "p2.ets"],
        &[("lib.ets", 0), ("p1.ets", 0), ("p2.ets", 0)],
        // The helper's access probe reads `page.ets`, which this fixture does
        // not have: the page's own caret is the single-page row above.
        None,
    );
    assert_provable_far_spelling(
        "aliased import",
        &[("lib.ets", ALIAS_LIB), ("page.ets", ALIASED)],
        &["lib.ets", "page.ets"],
        holder_whole,
        Some(holder_whole),
    );
    assert_provable_far_spelling(
        "re-export barrel",
        &[
            ("lib.ets", ALIAS_LIB),
            ("barrel.ets", BARREL),
            ("page.ets", BARREL_PAGE),
        ],
        &["lib.ets", "barrel.ets", "page.ets"],
        holder_whole,
        Some(holder_whole),
    );
}

/// The **destructuring** spelling over a value-flow read is refused, and the
/// refusal is **not** the alias hop's: the direct-call control
/// (`const { run } = makeHolder().box`) refuses exactly as the alias spelling
/// (`const { run } = f().box`) does, because the destructured-source reader does
/// not treat a member read whose head is a call as value flow. Both rows are
/// measured misses against the reference (which answers the whole set), kept
/// fail-closed here rather than answering the declaring file alone.
#[test]
fn a_destructured_spelling_over_a_value_flow_read_still_refuses() {
    const DIRECT: &str = "import { makeHolder } from './lib';\nconst { run } = makeHolder().box;\n";
    const ALIAS: &str =
        "import { makeHolder } from './lib';\nconst f = makeHolder;\nconst { run } = f().box;\n";
    for (id, page) in [("direct call control", DIRECT), ("declarator alias", ALIAS)] {
        let files = [("lib.ets", ALIAS_LIB), ("page.ets", page)];
        let project = Shape {
            language: language_for("lib.ets"),
            files: &files,
            open: &["lib.ets", "page.ets"],
            preload: true,
        }
        .build();
        let error = refused(&project, "lib.ets", &files, "run", 0);
        let RenameError::IncompleteProject(message) = &error else {
            panic!("[{id}] the unread destructuring source refuses the member's rename: {error:?}");
        };
        assert!(
            message.0.contains("cannot be resolved to this member"),
            "[{id}] the refusal names the undecidable spelling: {}",
            message.0
        );
    }
}

/// The other side of the same boundary: a **declarator chain past the expression
/// budget** (`c0 = makeHolder; c1 = c0; …; c3()`) is still not followed, so the
/// far spelling stays undecidable and the rename refuses — never a partial set.
/// The mismatch is the honest cost of the bounded alias hop, measured as a miss
/// against the reference that also answers the whole set here.
#[test]
fn a_declarator_chain_past_the_expression_budget_still_refuses() {
    const BUDGET_PAGE: &str = "import { makeHolder } from './lib';\nconst c0 = makeHolder;\nconst c1 = c0;\nconst c2 = c1;\nconst c3 = c2;\nc3().box.run();\n";
    let holder_whole = &[("lib.ets", 0), ("page.ets", 0)];
    let holder_partials: &[&[(&str, usize)]] = &[&[("lib.ets", 0)], &[("page.ets", 0)]];
    assert_proves_nothing_never_partial(
        "declarator chain past the budget",
        &[("lib.ets", ALIAS_LIB), ("page.ets", BUDGET_PAGE)],
        &["lib.ets", "page.ets"],
        holder_whole,
        holder_partials,
    );
}

/// One provable far spelling's two answers: the declaration-side rename is
/// `whole`, and — when the page's caret sits on a dotted **access** — the
/// access caret answers the same `access_whole`. A destructuring row passes
/// `None`: its page caret sits on the shorthand key's own **local** binding
/// (`const { run } = new Box()`), a different symbol's query, so the member's
/// set is asserted from the declaration alone.
fn assert_provable_far_spelling(
    id: &str,
    files: &[(&str, &str)],
    open: &[&str],
    whole: &[(&str, usize)],
    access_whole: Option<&[(&str, usize)]>,
) {
    let project = Shape {
        language: language_for("lib.ets"),
        files,
        open,
        preload: true,
    }
    .build();
    assert_eq!(
        renamed_pairs(&project, "lib.ets", files, "run", 0),
        pairs(whole),
        "[{id}] the provable far spelling joins the whole set"
    );
    if let Some(access_whole) = access_whole {
        assert_eq!(
            renamed_pairs(&project, "page.ets", files, "run", 0),
            pairs(access_whole),
            "[{id}] and the access caret answers the same whole set"
        );
    }
}

/// The provable far spellings stay **answered in full**: the body named
/// directly, the destructuring spelling, and the same use reached through a
/// re-export barrel. This is the other side of 's arbitration — refusing a
/// shape this layer *can* prove would be the regression, and each
/// declaration-side answer is the reference's whole set.
///
/// `access_whole` is the same set as answered from the page's **access** caret,
/// or `None` for the destructuring row whose page caret sits on the shorthand
/// key's own **local** binding (`const { run } = new Box()`): that caret is a
/// different symbol's query (the local), so the member's set is asserted only
/// from the declaration there.
#[test]
fn a_provable_far_spelling_still_answers_the_whole_set() {
    let direct = [
        ("lib.ets", "export class Box {\n  run(): void {}\n}\n"),
        (
            "page.ets",
            "import { Box } from './lib';\nconst a = new Box().run();\n",
        ),
    ];
    let destructured = [
        ("lib.ets", "export class Box {\n  run(): void {}\n}\n"),
        (
            "page.ets",
            "import { Box } from './lib';\nconst { run } = new Box();\n",
        ),
    ];
    let barrel = [
        ("lib.ets", "export class Box {\n  run(): void {}\n}\n"),
        ("barrel.ets", "export { Box } from './lib';\n"),
        (
            "page.ets",
            "import { Box } from './barrel';\nconst a = new Box().run();\n",
        ),
    ];
    let whole = &[("lib.ets", 0), ("page.ets", 0)];
    assert_provable_far_spelling(
        "direct construction",
        &direct,
        &["lib.ets", "page.ets"],
        whole,
        Some(whole),
    );
    assert_provable_far_spelling(
        "destructuring spelling",
        &destructured,
        &["lib.ets", "page.ets"],
        whole,
        None,
    );
    assert_provable_far_spelling(
        "re-export barrel",
        &barrel,
        &["lib.ets", "barrel.ets", "page.ets"],
        whole,
        Some(whole),
    );
}

/// The tokens this layer **decided** are never swallowed by 's refusal: a
/// same-named local read (the shield) is no member spelling, and an access this
/// layer proves names another body is excluded — both keep the declaring
/// file's own answer, exactly as the reference answers them.
#[test]
fn a_far_token_that_is_no_member_spelling_never_vetoes_the_round() {
    const SHIELD: &str =
        "import { makeHolder } from './lib';\nfunction g() {\n  const run = 1;\n  return run;\n}\n";
    const OTHER_BODY: &str =
        "class Other {\n  run(): void {}\n}\nconst o = new Other();\no.run();\n";
    for (id, page) in [("local shield", SHIELD), ("proved other body", OTHER_BODY)] {
        let files = [("lib.ets", ALIAS_LIB), ("page.ets", page)];
        let project = Shape {
            language: language_for("page.ets"),
            files: &files,
            open: &["lib.ets", "page.ets"],
            preload: true,
        }
        .build();
        assert_eq!(
            renamed_pairs(&project, "lib.ets", &files, "run", 0),
            pairs(&[("lib.ets", 0)]),
            "[{id}] the declaring file's own token is still answered"
        );
    }
}

/// The **conservative cost** registered and leaves in place, pinned so
/// it cannot grow unnoticed: two shapes whose far token the reference and this
/// layer both decline to touch, but for different reasons — an untyped receiver
/// with no relation to the declaring module, and a cyclic alias receiver — are
/// refused instead of answered, because this layer cannot *prove* either
/// exclusion. Neither is a declarator alias and neither is followed, so
/// each stays a measured **miss** (the reference answers `lib.ets:1+2` alone);
/// the R0 rule prefers that miss over the partial edit the same unproved
/// candidate causes on the shape.
///
/// `R0-MEMBER-RECEIVER-TYPE-INFERENCE`, registered by 's slice A: each row
/// is a known **miss**, not a defect. The two rows — an **untyped receiver** and
/// a **cyclic alias** — are **not** in 's upgrade surface: reads a
/// *declarator alias* (`const f = makeHolder; f()`) and neither row binds one,
/// so both keep the wholesale refusal above. The reference answers
/// `lib.ets:1+2` alone for them too (measured with 's probe), which makes
/// the refusal the conservative direction rather than a regression.
#[test]
fn the_unprovable_far_shapes_that_are_no_use_are_refused_as_the_conservative_cost() {
    const UNRELATED: &str = "function g(x) {\n  return x.run();\n}\n";
    for (id, page) in [
        ("untyped receiver", UNRELATED),
        ("cyclic alias", CYCLE_PAGE),
    ] {
        let files = [("lib.ets", ALIAS_LIB), ("page.ets", page)];
        let project = Shape {
            language: language_for("page.ets"),
            files: &files,
            open: &["lib.ets", "page.ets"],
            preload: true,
        }
        .build();
        let error = refused(&project, "lib.ets", &files, "run", 0);
        let RenameError::IncompleteProject(message) = &error else {
            panic!("[{id}] the unproved far token refuses the member's rename: {error:?}");
        };
        assert!(
            message.0.contains("cannot be resolved to this member"),
            "[{id}] the refusal names the undecidable access: {}",
            message.0
        );
    }
}
