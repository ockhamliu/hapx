//! The **union / intersection member surface** of a projected receiver
//! (`textDocument/hover` and `textDocument/completion`).
//!
//! # The measured reference (DevEco 26.0.0.851)
//!
//! Every expectation below was measured against the customized TypeScript the
//! repository's oracle baselines pin (DevEco Studio `26.0.0.851`, package
//! `4.9.5-h1.AllScenario.devecostudio.r578`) over a
//! read-only standard-LSP session (`initialize` → `aceProject/onModuleInitFinish`
//! → `didOpen` → `hover`/`completion`), with the fixture project a copy of
//! `tests/fixtures/project/minimal-valid/project`. The measured polarity:
//!
//! * a **union receiver's** member is answered as the **union property**:
//!   `(property) box: Box | Other` (the same member type on every constituent
//!   collapses: `(property) shared: string`), optional when any constituent
//!   marks it optional (`(property) box?: Option | undefined`), and a field on
//!   one constituent with a method on the other renders the union of the two
//!   (`(property) member: number | (() => number)`). It is **one** declaration,
//!   never one per constituent, and it is the same answer across files;
//! * member **completion** answers that same face: one item per name **every**
//!   constituent declares, in the first constituent's declaration order, with
//!   the merged type in the item's text (`box: Box | Other`, `kind` 5 for a
//!   value member and 2 for a callable). `A { shared; onlyA } | B { shared;
//!   onlyB }` lists **only** `shared`; `Holder & OtherHolder` lists every member
//!   of either side; a member one constituent lacks is no member at all
//!   (`TS2339`) and the list is empty; a cyclic alias (`TS2456`) is empty too;
//!   the second hop (`makeHolder().box.`) is the intersection of the member
//!   types' own members.
//!
//! # What this file pins
//!
//! The Rust answer is the shared [`crate::analysis::sdk_surface`] member face
//! folded by the written operator, so both features read it through one entry —
//! `SdkSurface::members_of_surface_type` — and the navigation family's union
//! member read (`definition`/`references`/`rename`) enumerates the same names.
//! The assertions are exact values, never counts, and
//! [`the_union_member_surface_agrees_with_the_navigation_axis`] pins the
//! agreement of the two faces on the same carets.
//!
//! # Alias expansion
//!
//! A `type` alias denotes the type its right-hand side writes, so `sdk_surface`
//! reads that expression and adopts it wherever a projected receiver type is
//! built (`SdkSurface::expand_alias_type`), and folds the member face through
//! the **same** `members_of_surface_type` entry — a union alias answers what the
//! written union answers, an intersection alias what the written intersection
//! answers. The tests below compare the alias fixture with an alias-free
//! control of the same program, so a second judgement path cannot hide in the
//! alias spelling.
//!
//! Expansion is bounded and fail-closed: a cycle, a chain past
//! `MAX_ALIAS_DEPTH`, and an alias whose union names an intrinsic/undecidable
//! constituent are refused whole (empty, incomplete), each registered below
//! with the measured reference answer. A generic alias to an anonymous object
//! type substitutes the reference's type arguments and lists that object face.
//! The reference also expands other generic aliases and object-type-literal
//! members that remain registered false negatives with their precise reason.
//!
//! Hover uses the reference's `(property)` kind tag and the owning
//! declaration's qualified name when the member face carries that identity.
//! This server still appends its own `declared at line …, character … in
//! <file>` line.
//!
//! An **optional** member adds **three** measured spelling differences.
//! Two of them are converged to the reference's bytes:
//!
//! * the **`?` marker** — the member face spells an optional value member
//!   `box?: Option | undefined` (the `?` marker plus the read type), on the
//!   **union** fold and on the **named** fold alike, so a union receiver, a
//!   single-body receiver, an inherited member, an alias-expanded union and an
//!   SDK member all state one spelling. The spelling is a rendering rule of
//!   `analysis::sdk_surface` and does **not** enter the surface's `ty`: that
//!   type is the declaration's own and `analysis::sdk_types` interns it for
//!   every relation/flow consumer, so a read-type `undefined` there would
//!   change what those consumers see ('s registered risk);
//! * the **completion `detail`** — it is that same rendered member line, so it
//!   carries the read type exactly like the headline and like the reference's
//!   item text (`box?: Option | undefined`);
//!
//! and **one** is permanently registered rather than silently absorbed:
//!
//! * the **`undefined` order**: a union's type spelling is the interned
//!   union's canonical structural-preorder order (`analysis::ty`'s
//!   `interner::union` sorts its members so that `A | B` and `B | A` are **one**
//!   `TyId`, and the shared display renders that order). The reference appends
//!   `undefined` last, so an optional member's read is `Option | undefined`
//!   there and `undefined | Option` here.
//!
//! The order cannot be converged from this face. The registration is
//! **permanent under the contract this repository keeps**: an optional
//! declaration's read and an explicit `box: Option | undefined` declaration
//! intern to the **same** `TyId` (the identity contract this file's own check
//! and `analysis::ty`'s tests pin), so one interned type has one rendering —
//! and a per-site spelling would still leave the explicit form in the old
//! order, which this issue keeps byte-identical.
//!
//! Both remaining routes were measured, not argued:
//!
//! * **display-layer reordering** (`analysis/ty/display.rs` sorting `undefined`
//!   last inside a union, identity untouched) converges this line and reds
//!   exactly these frozen pins: this file's
//!   [`an_explicit_undefined_member_is_a_registered_fail_closed_boundary`]
//!   (`type: undefined | Option`), `flow_narrowing`'s
//!   `the_shared_query_narrows_each_supported_shape` (the
//!   `expected: "undefined | string"` case), its
//!   `the_short_circuit_operator_result_types_match_the_reference` and
//!   `a_singleton_declared_undefined_accepts_the_write_and_reads_declared`, and
//!   `inference`'s `optional_chains_add_undefined`; every other target
//!   (`unit_types`, `type_ide`, `member_candidates`, `unit_features`,
//!   `type_check`, `nonexistent_member`, `crossfile_hover`, `import_completion`,
//!   `hover_declaration_scope`, `sdk_hover_docs`) stays green. So the cost is a
//!   deliberate re-baseline of five pinned byte strings, which the issue's
//!   contract forbids;
//! * **re-canonicalizing `interner::union`** (the other order) keeps the
//!   `A | B` / `B | A` identity but moves every union's interned id, and it
//!   flips the **same** five pinned bytes — strictly more than the display
//!   route for the same visible change.
//!
//! [`the_undefined_position_is_the_interned_union_s_own_order`] turns that
//! argument into checks: both written orders are one `TyId` with one rendering,
//! the optional read and the explicit declaration produce the same `type:`
//! line, and the same display function produces the strings those three other
//! suites pin.
//!
//! [`an_optional_member_stays_optional_in_the_union`] owns the measured
//! optional-shape evidence for all three, with its controls and anchors; the
//! named, SDK, inherited and alias-union faces are pinned beside it, as are the
//! explicit-declaration spellings (with and without spaces), the parenthesis an
//! optional callable constituent needs before `undefined` joins it, and the
//! flattening that keeps `A | B` beside `A` one union.
//!
//! Every fixture ends with a **dangling member spelling** (`const b =
//! makeHolder().;`): the completion assertions read the *last* such request, so
//! they list the whole member set instead of one prefix-filtered name — which
//! is what the reference's member list is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::ty::TyInterner;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::rename::prepare_rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{position_at, position_of};

// ---------------------------------------------------------------- the project

/// A hermetic temporary project: one `entry` module whose source root holds the
/// fixture files, and an [`AnalysisHost`] over it (the
/// `member_receiver_inference.rs` harness, reduced to what this file reads).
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
            config_digest: "union-member-surface".to_string(),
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

    /// The production preload, with a non-vacuous precondition: the fixture
    /// must enumerate and load real targets, or "complete table" would be a
    /// lie.
    fn preload(&mut self) {
        self.host.preload_project();
        let completeness = self.host.input_completeness();
        assert!(
            completeness.targets > 0 && completeness.loaded == completeness.targets,
            "the preload must enumerate and load real targets: {completeness:?}"
        );
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// Build the fixture: every file is written, every file is opened, then the
/// production preload runs (a complete input table).
fn fixture(files: &[(&str, &str)]) -> Project {
    let mut built = Project::new();
    for (name, text) in files {
        built.write(name, text);
    }
    for (name, text) in files {
        built.open(name, text);
    }
    built.preload();
    built
}

// ------------------------------------------------------------------ positions

/// The LSP position just after the **last** `needle`: the fixtures end with the
/// empty-prefix completion anchor, so this is the request that must list the
/// whole member set.
fn after_last(source: &str, needle: &str) -> lsp_types::Position {
    let at = source.rfind(needle).expect("fixture needle");
    position_at(source, at + needle.len())
}

/// The markdown body of the hover at the whole-word `needle` occurrence.
fn hover_at(
    project: &Project,
    file: &str,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> Option<String> {
    let snapshot = project.snapshot();
    let hovered = hover(
        &snapshot,
        &project.uri(file),
        position_of(text, needle, occurrence),
    )?;
    let lsp_types::HoverContents::Markup(markup) = hovered.contents else {
        panic!("hover uses markdown contents");
    };
    Some(markup.value)
}

fn completion_name(item: &lsp_types::CompletionItem) -> &str {
    item.filter_text.as_deref().unwrap_or(&item.label)
}

/// The completed `(member name, kind, detail)` triples at the last member request.
fn completion_at(
    project: &Project,
    file: &str,
    text: &str,
    needle: &str,
) -> Vec<(
    String,
    Option<lsp_types::CompletionItemKind>,
    Option<String>,
)> {
    let outcome = completion_outcome(
        &project.snapshot(),
        &project.uri(file),
        after_last(text, needle),
    );
    outcome
        .items
        .iter()
        .map(|item| {
            (
                completion_name(item).to_owned(),
                item.kind,
                item.detail.clone(),
            )
        })
        .collect()
}

/// The labels of the completed items, in answer order.
fn labels(project: &Project, file: &str, text: &str, needle: &str) -> Vec<String> {
    completion_at(project, file, text, needle)
        .into_iter()
        .map(|(label, _, _)| label)
        .collect()
}

/// A field member triple.
fn field(
    label: &str,
    detail: &str,
) -> (
    String,
    Option<lsp_types::CompletionItemKind>,
    Option<String>,
) {
    (
        label.to_string(),
        Some(lsp_types::CompletionItemKind::FIELD),
        Some(detail.to_string()),
    )
}

/// A method member triple.
fn method(
    label: &str,
    detail: &str,
) -> (
    String,
    Option<lsp_types::CompletionItemKind>,
    Option<String>,
) {
    (
        label.to_string(),
        Some(lsp_types::CompletionItemKind::METHOD),
        Some(detail.to_string()),
    )
}

// ------------------------------------------------------------- SDK fixture

/// A hermetic **project + SDK**: the SDK publishes `dts` as `@ohos.optional`,
/// and the page imports its value so the member is answered by the shared
/// member face rather than by the anchor file's own declaration path.
struct SdkProject {
    host: AnalysisHost,
    page: String,
    page_text: &'static str,
}

const SDK_ROOT: &str = "/optional-sdk/sdk";
const SDK_DECLARATION: &str = "/optional-sdk/sdk/openharmony/ets/api/@ohos.optional.d.ts";
const SDK_PACKAGE: &str = "/optional-sdk/sdk/sdk-pkg.json";
const SDK_PROJECT_ROOT: &str = "/optional-sdk/project";
const SDK_PAGE: &str = "/optional-sdk/project/entry/src/main/ets/Index.ets";

fn sdk_fixture(dts: &str, page_text: &'static str) -> SdkProject {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_PAGE, page_text.to_string())
        .add_file(SDK_DECLARATION, dts.to_string())
        .add_file(
            SDK_PACKAGE,
            "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n",
        );
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(SDK_PROJECT_ROOT),
        workspace_uri: path_to_uri(Path::new(SDK_PROJECT_ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(SDK_PROJECT_ROOT).join("entry"),
            source_root: PathBuf::from(SDK_PROJECT_ROOT).join("entry/src/main/ets"),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "optional-union-member".to_string(),
    });
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let page = path_to_uri(Path::new(SDK_PAGE));
    host.open(Document::from_path(
        page.clone(),
        Path::new(SDK_PAGE),
        1,
        page_text,
    ));
    SdkProject {
        host,
        page,
        page_text,
    }
}

/// The completed `(member name, kind, detail)` triples of the SDK page's last request
/// for `needle`.
fn completion_at_uri(
    sdk: &SdkProject,
    needle: &str,
) -> Vec<(
    String,
    Option<lsp_types::CompletionItemKind>,
    Option<String>,
)> {
    let at = sdk.page_text.rfind(needle).expect("fixture needle");
    let outcome = completion_outcome(
        &sdk.host.snapshot(),
        &sdk.page,
        position_at(sdk.page_text, at + needle.len()),
    );
    outcome
        .items
        .iter()
        .map(|item| {
            (
                completion_name(item).to_owned(),
                item.kind,
                item.detail.clone(),
            )
        })
        .collect()
}

// ------------------------------------------------------------------ fixtures

/// Two same-file constituents whose member types differ. `const a` is the hover
/// anchor; `const b` is the empty-prefix member-set anchor for the first hop and
/// the second hop alike.
const UNION: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: Other = new Other();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\nconst b = makeHolder().box.;\n";

/// The same union across files: the constituents and their member types live in
/// `lib.ets`, the union-returning helper and the access on `page.ets`.
const UNION_LIB: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Other {\n  run(): number { return 2; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\n";

const UNION_PAGE: &str = "import { Holder, OtherHolder } from './lib';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\nconst b = makeHolder().box.;\n";

/// One constituent per file: `holder.ets`, `other.ets`, and the page naming the
/// union.
const SPLIT_HOLDER: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\n";

const SPLIT_OTHER: &str = "import { Box } from './holder';\nexport class Other {\n  run(): number { return 2; }\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\n";

const SPLIT_PAGE: &str = "import { Holder } from './holder';\nimport { OtherHolder } from './other';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\nconst b = makeHolder().box.;\n";

// ------------------------------------------------- the union member surface

/// **The union member surface.** A union receiver answers the members every
/// constituent declares: `hover` on the access is the union property
/// (`box: Box | Other`, the reference's `(property) box: Box | Other` under this
/// server's own headline and location conventions), member `completion` lists
/// that one name with the merged type, and the second hop
/// `makeHolder().box.` lists the members the *member types* agree on.
#[test]
fn the_union_member_surface_answers_every_constituents_member() {
    let files = [("lib.ets", UNION)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", UNION, "box", 2),
        Some(
            "```ets\nbox: Box | Other\n```\n\ndeclared at line 7, character 2 in \
             lib.ets\n\ntype: Box | Other"
                .to_string()
        ),
        "the access answers the union property, not one constituent's declaration"
    );
    assert_eq!(
        labels(&project, "lib.ets", UNION, "makeHolder()."),
        vec!["box".to_string()],
        "completion lists the one name every constituent declares"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", UNION, "makeHolder()."),
        vec![field("box", "box: Box | Other")],
        "with the union type in the detail"
    );
    assert_eq!(
        labels(&project, "lib.ets", UNION, "makeHolder().box."),
        Vec::<String>::new(),
        "REGISTERED BOUNDARY: the second hop answers nothing. The receiver of that \
         spelling is the *identifier* `box` (the chain tail), so the request enters the \
         identifier-receiver member path — which resolves a module-level name, not a \
         member of a projected type — and not the union face this issue wires. The \
         reference lists the member types' common members (`run(): number`). The bound is \
         the same for a single-body receiver, so it is not a union regression"
    );
}

/// **The intersection of the constituents is the answer.** A member only one
/// constituent declares is no member of the union: completion lists exactly the
/// shared name and nothing else (the reference's `M1`: `A { shared; onlyA } |
/// B { shared; onlyB }` lists `shared` alone), and `hover` on the unshared name
/// answers nothing — the reference's `TS2339` on that access, where the readable
/// constituent alone used to answer.
#[test]
fn the_union_member_surface_is_the_intersection_of_the_constituents() {
    const TEXT: &str = "class A {\n  shared: string = '';\n  onlyA: number = 1;\n}\nclass B {\n  shared: string = '';\n  onlyB: number = 2;\n}\nfunction make(): A | B { return new A(); }\nconst a = make().shared;\nconst b = make().onlyA;\nconst c = make().;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        labels(&project, "lib.ets", TEXT, "make()."),
        vec!["shared".to_string()],
        "only the name every constituent declares is offered"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "onlyA", 1),
        None,
        "an unshared member is not a member of the union, so hover refuses it"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "shared", 2),
        Some(
            "```ets\nshared: string\n```\n\ndeclared at line 1, character 2 in lib.ets\n\ntype: string"
                .to_string()
        ),
        "and the shared member answers the (identically typed) union property"
    );
}

/// **A constituent that does not declare the member takes the whole answer
/// down.** `OtherHolder` without `box` makes the union's `box` non-existent
/// (`TS2339` in the reference), so `hover` and member `completion` both answer
/// nothing — never `Holder.box` alone.
#[test]
fn a_constituent_without_the_member_makes_the_union_answer_nothing() {
    const TEXT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 1),
        None,
        "the union has no `box`, so the access answers nothing"
    );
    assert_eq!(
        labels(&project, "lib.ets", TEXT, "makeHolder()."),
        Vec::<String>::new(),
        "and the member list is empty"
    );
}

/// **The union member surface spans files.** The constituents and their members
/// may be declared anywhere the module graph reaches: the page's access
/// answers the same union property, completion lists the same name, and a union
/// whose constituents live in two different files answers identically.
#[test]
fn the_union_member_surface_spans_files() {
    let files = [("lib.ets", UNION_LIB), ("page.ets", UNION_PAGE)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "page.ets", UNION_PAGE, "box", 0),
        Some(
            "```ets\nbox: Box | Other\n```\n\ndeclared at line 7, character 2 in \
             lib.ets\n\ntype: Box | Other"
                .to_string()
        ),
        "the cross-file access answers the union property"
    );
    assert_eq!(
        completion_at(&project, "page.ets", UNION_PAGE, "makeHolder()."),
        vec![field("box", "box: Box | Other")],
        "and its member list is the same face"
    );

    let split = [
        ("holder.ets", SPLIT_HOLDER),
        ("other.ets", SPLIT_OTHER),
        ("page.ets", SPLIT_PAGE),
    ];
    let project = fixture(&split);
    assert_eq!(
        hover_at(&project, "page.ets", SPLIT_PAGE, "box", 0),
        Some(
            "```ets\nbox: Box | Other\n```\n\ndeclared at line 4, character 2 in \
             holder.ets\n\ntype: Box | Other"
                .to_string()
        ),
        "a union whose constituents are declared in two files answers every one of them"
    );
    assert_eq!(
        labels(&project, "page.ets", SPLIT_PAGE, "makeHolder()."),
        vec!["box".to_string()],
        "and completion reads the same two-file face"
    );
}

/// **A three-file, three-constituent union.** Each constituent lives in its own
/// file: the reference renders `box: Box | Other | Third`, so the merged type
/// keeps every constituent's member type in written order and the member list
/// still carries one name.
#[test]
fn the_union_member_surface_spans_three_files() {
    const FIRST: &str = "export class Box {\n  run(): number { return 1; }\n}\nexport class Holder {\n  box: Box = new Box();\n}\n";
    const SECOND: &str = "export class Other {\n  run(): number { return 2; }\n}\nexport class OtherHolder {\n  box: Other = new Other();\n}\n";
    const THIRD: &str = "export class Third {\n  run(): number { return 3; }\n}\nexport class ThirdHolder {\n  box: Third = new Third();\n}\n";
    const PAGE: &str = "import { Holder } from './first';\nimport { OtherHolder } from './second';\nimport { ThirdHolder } from './third';\nfunction makeHolder(): Holder | OtherHolder | ThirdHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [
        ("first.ets", FIRST),
        ("second.ets", SECOND),
        ("third.ets", THIRD),
        ("page.ets", PAGE),
    ];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "page.ets", PAGE, "box", 0),
        Some(
            "```ets\nbox: Box | Other | Third\n```\n\ndeclared at line 4, character 2 \
             in first.ets\n\ntype: Box | Other | Third"
                .to_string()
        ),
        "every constituent's member type joins the union, in written order"
    );
    assert_eq!(
        labels(&project, "page.ets", PAGE, "makeHolder()."),
        vec!["box".to_string()],
        "and the member list is still one name"
    );
}

/// **An intersection answers every side's members.** `Holder & OtherHolder`
/// declares each side's own member (`box` and `extra`), which is the reference's
/// two-item answer — not the union's intersection rule.
#[test]
fn an_intersection_answers_every_sides_members() {
    const TEXT: &str = "class Holder {\n  box: string = '';\n}\nclass OtherHolder {\n  extra: number = 0;\n}\nfunction makeHolder(): Holder & OtherHolder { return null!; }\nconst a = makeHolder().box;\nconst b = makeHolder().extra;\nconst c = makeHolder().;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        labels(&project, "lib.ets", TEXT, "makeHolder()."),
        vec!["box".to_string(), "extra".to_string()],
        "an intersection declares both sides' members"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "extra", 1),
        Some(
            "```ets\nextra: number\n```\n\ndeclared at line 4, character 2 in lib.ets".to_string()
        ),
        "and either side's member answers its own type"
    );
}

/// **A cyclic alias union answers nothing.** `type A = B | Holder; type B = A`
/// names no enumerable body set, so the expansion stops at the revisited
/// declaration ([`crate::analysis::sdk_surface::Degradation::HeritageCycle`])
/// and the union face is refused whole: completion is empty and incomplete.
/// The reference answers `any` for the access's hover (`TS2456` on the alias)
/// and an empty completion list; this stage's hover answers nothing, the
/// rendering boundary registers for a member the face does not carry.
#[test]
fn a_cyclic_alias_union_answers_nothing() {
    const TEXT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\ntype A = B | Holder;\ntype B = A;\nfunction makeHolder(): A { return new Holder(); }\nconst x = makeHolder().box;\nconst y = makeHolder().;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 1),
        None,
        "REGISTERED BOUNDARY: the cyclic face answers no hover; the reference          answers the error type `any`"
    );
    assert_eq!(
        completion_whole(&project, "lib.ets", TEXT, "makeHolder()."),
        (Vec::new(), false),
        "and lists no member, incomplete so the client knows the face was not read"
    );

    // A pure self-alias is the same refusal: the expanded type never leaves the
    // alias name, so the projected type keeps that one name and the historical
    // name-keyed hover answers (the reference answers `any` there too).
    const SELF: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\ntype A = A;\nfunction makeHolder(): A { return null!; }\nconst x = makeHolder().box;\nconst y = makeHolder().;\n";
    let project = fixture(&[("lib.ets", SELF)]);
    assert_eq!(
        hover_at(&project, "lib.ets", SELF, "box", 1),
        Some(
            "```ets\n(property) Holder.box: Box\n```\n\ndeclared at line 4, character 2"
                .to_string()
        ),
        "REGISTERED BOUNDARY: `type A = A` keeps the single-name spelling, so the          name-keyed hover answers; the reference answers the error type `any`"
    );
    assert_eq!(
        completion_whole(&project, "lib.ets", SELF, "makeHolder()."),
        (Vec::new(), false),
        "and the member face stays refused"
    );
}

/// **The `T | undefined` boundary is fail-closed, and only that boundary.** A
/// type explicitly written `Option | undefined` is a union whose `undefined`
/// constituent this surface cannot resolve to a declaration, so the union's
/// member face is refused whole — where the reference lists `Option`'s members
/// (`value?: string | undefined`). The contrast is asserted on the **same**
/// request: the identical receiver annotated `Option` answers, so the refusal is
/// that one boundary and not a general refusal of unions.
///
/// The union receiver's own member face is answered either way (asserted first):
/// `makeHolder(): Holder | OtherHolder` still lists `box`, and only the member
/// *type* written with `undefined` is refused.
#[test]
fn an_explicit_undefined_member_is_a_registered_fail_closed_boundary() {
    const UNION_RECEIVER: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box: Option | undefined;\n}\nclass OtherHolder {\n  box: Option | undefined;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", UNION_RECEIVER)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", UNION_RECEIVER, "box", 2),
        Some(
            "```ets\nbox: Option | undefined\n```\n\ndeclared at line 4, character 2 \
             in lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "the union property itself is still answered (the receiver's union resolves)"
    );
    assert_eq!(
        labels(&project, "lib.ets", UNION_RECEIVER, "makeHolder()."),
        vec!["box".to_string()],
        "and the member name is still offered"
    );

    // The same member-face request, twice: `Option` resolves, `Option |
    // undefined` does not.
    const RESOLVED: &str =
        "class Option {\n  value?: string;\n}\nconst o: Option = new Option();\nconst a = o.;\n";
    let files = [("lib.ets", RESOLVED)];
    let project = fixture(&files);
    assert_eq!(
        labels(&project, "lib.ets", RESOLVED, "o."),
        vec!["value".to_string()],
        "a resolvable named type answers its members"
    );

    const NULLABLE: &str = "class Option {\n  value?: string;\n}\nconst o: Option | undefined = new Option();\nconst a = o.;\n";
    let files = [("lib.ets", NULLABLE)];
    let project = fixture(&files);
    assert_eq!(
        labels(&project, "lib.ets", NULLABLE, "o."),
        Vec::<String>::new(),
        "REGISTERED BOUNDARY: a `| undefined` constituent is no declaration this \
         surface resolves, so the whole member face is refused; the reference lists \
         `Option`'s members. Only the union written with `undefined` is refused — the \
         contrast above answers"
    );
}

/// **A single-body receiver keeps its declaration identity.** One constituent
/// is no union: hover names the owner-qualified property and completion keeps
/// the single declaration's own member detail.
#[test]
fn a_single_body_receiver_uses_the_qualified_property_headline() {
    const TEXT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nfunction makeHolder(): Holder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 1),
        Some(
            "```ets\n(property) Holder.box: Box\n```\n\ndeclared at line 4, character \
             2\n\ntype: Box"
                .to_string()
        ),
        "the single-body member names its owner and property kind"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "makeHolder()."),
        vec![field("box", "box: Box")],
        "and the single-body completion keeps its own detail"
    );
}

/// **An optional member stays optional in the union, and its read admits
/// `undefined`.** The reference marks the union property optional when *any*
/// constituent does and states the **read** type, which includes `undefined`:
/// measured verbatim over a read-only standard-LSP session on DevEco `26.0.0.851`
/// (`standardIndex.js` SHA-256
/// `9b189bd4e50ffbd640ff4643af855dcc527061e0b4289c78b81b66400952e535`, compiler
/// SHA-256 `a5edb97fa194adb6a0cb4dd45ec924371c98982e051303c580dec3721169d514`)
/// for exactly the `BOTH` fixture below, the union access hovers as
/// `(property) box?: Option | undefined` and its member completion item is
/// `box?: Option | undefined`. The same probe's controls fix the rule: optional
/// on **one** constituent answers the same; optional on **none** answers
/// `(property) box: Option`; differing constituent member types answer
/// `(property) box?: Option | Other | undefined` (the written constituent types
/// in written order, with `undefined` last); and a **single-body** receiver with
/// the same optional member answers `(property) Holder.box?: Option |
/// undefined` — so the `undefined` is the optional declaration's read type on
/// this path too, not a union artefact. The `ONE` and `SINGLE` controls are
/// pinned below as well.
///
/// These bytes are now the reference's own, with the deliberate `(property)`
/// kind tag and this server's `declared at …` line remaining the two documented
/// rendering conventions above ( converged the `?` marker and the
/// completion `detail`). One spelling difference stays, pinned below as the
/// measured native bytes:
///
/// 1. **Order.** `undefined` renders **first** in the `type:` line
///    (`undefined | Option`) where the reference puts it last. The line is not
///    this face's own spelling: the read's `undefined` is folded at the member
///    read (`analysis::infer.rs::declared_member_ty` — an optional declaration
///    reads `union(vec![ty, undefined()])` — and a union receiver distributes
///    that read across its constituents before unioning the answers), and every
///    union renders in the interned union's **canonical structural-preorder
///    order** (`analysis::ty`'s `interner::union` sorts its members so `A | B`
///    and `B | A` are one `TyId`, and `TyData::Undefined` precedes a named
///    reference in that order). It is therefore uniform across the crate rather
///    than special to this face: the identical `type:` line is the explicit
///    `box: Option | undefined` declaration's, which must stay byte-identical,
///    and one `TyId` can carry only one rendering. This is a **permanent**
///    registration, not a pending one — the two ways out (re-canonicalizing
///    `interner::union`, a non-goal of, or a second display order in
///    `analysis/ty/display.rs`) each flip the explicit member's pin and the
///    existing display pins in `analysis/flow_narrowing.rs` /
///    `analysis/inference.rs`.
///    [`the_undefined_position_is_the_interned_union_s_own_order`] checks that
///    argument directly.
///
/// The `SINGLE` control below keeps 's measured rule on the **non-union**
/// path: making the union assertion state `undefined` cannot be paid for by
/// turning the optional-declaration fold off.
#[test]
fn an_optional_member_stays_optional_in_the_union() {
    const BOTH: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option;\n}\nclass OtherHolder {\n  box?: Option;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\nconst c = makeHolder().box.;\n";
    let files = [("lib.ets", BOTH)];
    let project = fixture(&files);
    assert_eq!(
        labels(&project, "lib.ets", BOTH, "makeHolder()."),
        vec!["box".to_string()],
        "an optional member of every constituent is a member of the union"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", BOTH, "makeHolder()."),
        vec![field("box", "box?: Option | undefined")],
        "the completion detail carries the reference's read-type spelling, byte for \
         byte: the `?` marker plus the declared constituents with `undefined` last"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", BOTH, "box", 2),
        Some(
            "```ets\nbox?: Option | undefined\n```\n\ndeclared at line 4, character 2 in \
             lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "and the hover headline is the reference's `box?: Option | undefined` while the \
         `type:` line keeps the interned union's canonical order"
    );
    assert_eq!(
        labels(&project, "lib.ets", BOTH, "makeHolder().box."),
        Vec::<String>::new(),
        "REGISTERED BOUNDARY: the second hop answers nothing — its receiver is the \
         identifier `box`, which enters the identifier-receiver member path rather than \
         the union face (the same bound as the single-body control). The reference lists \
         `Option`'s members"
    );

    const ONE: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option;\n}\nclass OtherHolder {\n  box: Option = new Option();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", ONE)];
    let project = fixture(&files);
    assert_eq!(
        labels(&project, "lib.ets", ONE, "makeHolder()."),
        vec!["box".to_string()],
        "optional on one constituent is optional in the union (the reference's rule)"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", ONE, "makeHolder()."),
        vec![field("box", "box?: Option | undefined")],
        "one optional constituent is enough for the same read-type spelling"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", ONE, "box", 2),
        Some(
            "```ets\nbox?: Option | undefined\n```\n\ndeclared at line 4, character 2 in \
             lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "and one optional constituent is enough: the read admits `undefined` exactly as \
         it does when both are optional (the reference answers the same \
         `(property) box?: Option | undefined` for this fixture)"
    );

    // The **non-union** control on the same shape ('s rule, and the
    // reference's `(property) Holder.box?: Option | undefined`): a single-body
    // receiver's optional member read carries `undefined` too. It is asserted
    // here so that making the union expectation state `undefined` can never be
    // paid for by turning the optional-declaration fold off.
    const SINGLE: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option;\n}\nfunction makeHolder(): Holder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", SINGLE)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", SINGLE, "box", 1),
        Some(
            "```ets\n(property) Holder.box?: Option | undefined\n```\n\ndeclared at line \
             4, character 2\n\ntype: undefined | Option"
                .to_string()
        ),
        "the same optional member of a single-body receiver still reads \
         `Option | undefined` (the reference's `(property) Holder.box?: Option | \
         undefined`), so the fold is the measured behavior on the non-union path too"
    );
}

/// **A same-named shield does not shadow the union member.** A local `box`
/// binding visible at the access is a different symbol: the reference answers
/// the union property (measured with `const box = 1;` in scope), and so does
/// this face, while the local binding keeps its own hover where it is spelled.
#[test]
fn a_same_named_shield_does_not_shadow_the_union_member() {
    const TEXT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Other {\n  run(): number { return 2; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n  box: Other = new Other();\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nfunction f() {\n  const box = 1;\n  return makeHolder().box;\n}\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 3),
        Some(
            "```ets\nbox: Box | Other\n```\n\ndeclared at line 7, character 2 in \
             lib.ets\n\ntype: Box | Other"
                .to_string()
        ),
        "the access answers the union member, not the same-named local"
    );
}

/// **A union that repeats a constituent states one type.** `Holder | Holder`
/// declares each member once, with that member's own type — not the same type
/// twice.
#[test]
fn a_repeated_constituent_states_one_type() {
    const TEXT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nfunction makeHolder(): Holder | Holder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 1),
        Some(
            "```ets\nbox: Box\n```\n\ndeclared at line 4, character 2 in lib.ets\n\ntype: Box"
                .to_string()
        ),
        "a repeated constituent contributes one type"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "makeHolder()."),
        vec![field("box", "box: Box")],
        "and one member"
    );
}

/// **One face, two features.** On the same carets the navigation axis and the
/// read-only surface agree: the union access caret has declarations and is
/// renameable exactly when hover answers the member, and a member the union does
/// not carry is refused by both. This is the "no second judgement" evidence for
#[test]
fn the_union_member_surface_agrees_with_the_navigation_axis() {
    let files = [("lib.ets", UNION)];
    let project = fixture(&files);
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");

    // The access caret names a member of every constituent: `definition` answers
    // both declarations, `prepareRename` advertises the token, hover answers the
    // same face and completion lists the same name.
    let access = position_of(UNION, "box", 2);
    assert_eq!(
        definitions(&snapshot, &uri, access).len(),
        2,
        "definition answers both constituents' declarations"
    );
    assert!(
        prepare_rename(&snapshot, &uri, access).is_some(),
        "and the access caret is renameable"
    );
    assert!(
        hover_at(&project, "lib.ets", UNION, "box", 2).is_some(),
        "hover answers the same caret"
    );
    assert_eq!(
        labels(&project, "lib.ets", UNION, "makeHolder()."),
        vec!["box".to_string()],
        "and completion lists it"
    );

    // A member one constituent lacks: the navigation axis refuses the whole
    // access, and so do hover and completion — no axis answers a partial face.
    const MISSING: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\nclass OtherHolder {\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let files = [("lib.ets", MISSING)];
    let project = fixture(&files);
    let snapshot = project.snapshot();
    let uri = project.uri("lib.ets");
    let access = position_of(MISSING, "box", 1);
    assert!(
        definitions(&snapshot, &uri, access).is_empty(),
        "the navigation axis refuses the access"
    );
    assert!(
        prepare_rename(&snapshot, &uri, access).is_none(),
        "and advertises no edit"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", MISSING, "box", 1),
        None,
        "hover refuses it too"
    );
    assert_eq!(
        labels(&project, "lib.ets", MISSING, "makeHolder()."),
        Vec::<String>::new(),
        "and completion lists nothing"
    );
}

/// The completion outcome at the last member request: the labels plus whether
/// the answer is the whole list.
fn completion_whole(
    project: &Project,
    file: &str,
    text: &str,
    needle: &str,
) -> (Vec<String>, bool) {
    let outcome = completion_outcome(
        &project.snapshot(),
        &project.uri(file),
        after_last(text, needle),
    );
    (
        outcome
            .items
            .iter()
            .map(|item| completion_name(item).to_owned())
            .collect(),
        outcome.complete,
    )
}

/// **A name that is a value on any constituent is stated as a type**, in either
/// declaration order. The reference renders a field on one constituent and a
/// method on the other as `(property) member: number | (() => number)` — the
/// type spelling, with the callable constituent parenthesized — and still lists
/// it once, in both orders. This server answers the same text (its own headline
/// conventions aside); the method-first order differs only in the union's
/// constituent order, the same known divergence the diagnostics axis registers.
///
/// A member that is **callable on every constituent** keeps the declaration
/// spelling instead (the reference's `(method) run(): number`), which the
/// control below pins; a callable union whose constituents *disagree* on the
/// result still answers the first constituent's label and is a registered
/// boundary.
#[test]
fn a_union_of_a_field_and_a_method_states_the_type_spelling() {
    const FIELD_FIRST: &str = "class A {\n  member: number = 2;\n}\nclass B {\n  member(): number { return 1; }\n}\nfunction make(): A | B { return new A(); }\nconst a = make().member;\nconst b = make().;\n";
    let files = [("lib.ets", FIELD_FIRST)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", FIELD_FIRST, "member", 2),
        Some(
            "```ets\nmember: number | (() => number)\n```\n\ndeclared at line 1, character 2 in \
             lib.ets\n\ntype: number | (() => number)"
                .to_string()
        ),
        "the field-first order answers the reference's type spelling"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", FIELD_FIRST, "make()."),
        vec![field("member", "member: number | (() => number)")],
        "and lists it once, as a value member"
    );

    const METHOD_FIRST: &str = "class A {\n  member(): number { return 1; }\n}\nclass B {\n  member: number = 2;\n}\nfunction make(): A | B { return new A(); }\nconst a = make().member;\nconst b = make().;\n";
    let files = [("lib.ets", METHOD_FIRST)];
    let project = fixture(&files);
    assert_eq!(
        completion_at(&project, "lib.ets", METHOD_FIRST, "make()."),
        vec![field("member", "member: (() => number) | number")],
        "REGISTERED BOUNDARY (order only): the reference spells `number | (() => \
         number)` in both orders; this server keeps the written order, so a \
         method-first union reads `(() => number) | number`"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", METHOD_FIRST, "member", 2),
        Some(
            "```ets\nmember: (() => number) | number\n```\n\ndeclared at line 1, character 2 in \
             lib.ets\n\ntype: number | (() => number)"
                .to_string()
        ),
        "and its hover states the same member as a value, in the written order"
    );

    const METHOD_SAME: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\nfunction make(): A | B { return new A(); }\nconst a = make().run;\nconst b = make().;\n";
    let files = [("lib.ets", METHOD_SAME)];
    let project = fixture(&files);
    assert_eq!(
        hover_at(&project, "lib.ets", METHOD_SAME, "run", 2),
        Some(
            "```ets\n(method) A.run(): number\n```\n\ndeclared at line 1, character 2 in \
             lib.ets\n\ntype: () => number"
                .to_string()
        ),
        "a uniformly callable member keeps the first constituent owner and declaration spelling"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", METHOD_SAME, "make()."),
        vec![(
            "run".to_string(),
            Some(lsp_types::CompletionItemKind::METHOD),
            Some("run(): number".to_string())
        )],
        "and its completion follows suit"
    );

    const METHOD_DIFFERENT: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): string { return 'x'; }\n}\nfunction make(): A | B { return new A(); }\nconst a = make().run;\nconst b = make().;\n";
    let files = [("lib.ets", METHOD_DIFFERENT)];
    let project = fixture(&files);
    assert_eq!(
        completion_at(&project, "lib.ets", METHOD_DIFFERENT, "make()."),
        vec![(
            "run".to_string(),
            Some(lsp_types::CompletionItemKind::METHOD),
            Some("run(): number".to_string())
        )],
        "REGISTERED BOUNDARY: a callable union whose constituents disagree on the \
         result answers the first constituent's signature label; the reference \
         merges the results into `run(): string | number`"
    );
}

/// **A `type` alias that *is* a union reads the expanded face**.
///
/// The reference expands the alias before reading the receiver, so the member
/// face is the same one the written union answers: hover
/// `(property) box: BoxA | BoxB` and completion **one** item,
/// `box: BoxA | BoxB` (`kind` 5, `isIncomplete: false`). The alias fixture and
/// the alias-free control below are the same program except for the written
/// spelling — the assertions compare the two answers, which is the issue's
/// "same implementation" criterion: one alias expansion feeding the one
/// operator fold, never a second judgement.
#[test]
fn an_alias_typed_union_receiver_reads_the_expanded_face() {
    const ALIAS_UNION: &str = "class BoxA {\n  a: number = 1;\n}\nclass BoxB {\n  b: number = 2;\n}\nclass HolderAliasA {\n  box: BoxA = new BoxA();\n}\nclass HolderAliasB {\n  box: BoxB = new BoxB();\n}\ntype Both = HolderAliasA | HolderAliasB;\nfunction mkAlias(): Both { return new HolderAliasA(); }\nconst a = mkAlias().box;\nconst b = mkAlias().;\n";
    // Byte-for-byte the same program with the written operator instead of the
    // alias; the declaration lines after the substitution are unchanged.
    const DIRECT_UNION: &str = "class BoxA {\n  a: number = 1;\n}\nclass BoxB {\n  b: number = 2;\n}\nclass HolderAliasA {\n  box: BoxA = new BoxA();\n}\nclass HolderAliasB {\n  box: BoxB = new BoxB();\n}\n// alias-free control\nfunction mkAlias(): HolderAliasA | HolderAliasB { return new HolderAliasA(); }\nconst a = mkAlias().box;\nconst b = mkAlias().;\n";
    let alias = fixture(&[("lib.ets", ALIAS_UNION)]);
    let direct = fixture(&[("lib.ets", DIRECT_UNION)]);
    let expected_hover = "```ets\nbox: BoxA | BoxB\n```\n\ndeclared at line 7, character 2 \
                          in lib.ets\n\ntype: BoxA | BoxB";
    assert_eq!(
        hover_at(&alias, "lib.ets", ALIAS_UNION, "box", 2),
        Some(expected_hover.to_string()),
        "the alias receiver answers the union property (reference: \
         `(property) box: BoxA | BoxB`)"
    );
    assert_eq!(
        hover_at(&direct, "lib.ets", DIRECT_UNION, "box", 2),
        Some(expected_hover.to_string()),
        "and the written union answers the same face"
    );
    let expected_items = vec![field("box", "box: BoxA | BoxB")];
    assert_eq!(
        completion_at(&alias, "lib.ets", ALIAS_UNION, "mkAlias()."),
        expected_items,
        "completion lists the one name (reference: one kind-5 item)"
    );
    assert_eq!(
        completion_whole(&alias, "lib.ets", ALIAS_UNION, "mkAlias()."),
        (vec!["box".to_string()], true),
        "and the list is the whole one"
    );
    assert_eq!(
        completion_at(&alias, "lib.ets", ALIAS_UNION, "mkAlias()."),
        completion_at(&direct, "lib.ets", DIRECT_UNION, "mkAlias()."),
        "the alias and the written union are one implementation"
    );
}

/// **A `type` alias that *is* an intersection reads both sides**.
///
/// Reference: completion **two** items (`a: number`, `b: number`) and hover
/// `(property) HA.a: number`. The native hover keeps 's intersection
/// convention (`a: number`, one declaration of the first side) and is asserted
/// against the written-intersection control, so the alias cannot grow a second
/// answer.
#[test]
fn an_alias_typed_intersection_reads_both_sides() {
    const ALIAS_INTERSECTION: &str = "class HA {\n  a: number = 1;\n}\nclass HB {\n  b: number = 2;\n}\ntype BothAnd = HA & HB;\nfunction mkAnd(): BothAnd { return null!; }\nconst a = mkAnd().a;\nconst b = mkAnd().;\n";
    const DIRECT_INTERSECTION: &str = "class HA {\n  a: number = 1;\n}\nclass HB {\n  b: number = 2;\n}\n// alias-free control\nfunction mkAnd(): HA & HB { return null!; }\nconst a = mkAnd().a;\nconst b = mkAnd().;\n";
    let alias = fixture(&[("lib.ets", ALIAS_INTERSECTION)]);
    let direct = fixture(&[("lib.ets", DIRECT_INTERSECTION)]);
    assert_eq!(
        hover_at(&alias, "lib.ets", ALIAS_INTERSECTION, "a", 2),
        Some("```ets\na: number\n```\n\ndeclared at line 1, character 2 in lib.ets".to_string()),
        "the intersection member answers (reference: `(property) HA.a: number`)"
    );
    assert_eq!(
        completion_at(&alias, "lib.ets", ALIAS_INTERSECTION, "mkAnd()."),
        vec![field("a", "a: number"), field("b", "b: number")],
        "both sides are listed (reference: two items `a: number`, `b: number`)"
    );
    assert_eq!(
        completion_whole(&alias, "lib.ets", ALIAS_INTERSECTION, "mkAnd()."),
        (vec!["a".to_string(), "b".to_string()], true)
    );
    assert_eq!(
        hover_at(&alias, "lib.ets", ALIAS_INTERSECTION, "a", 2),
        hover_at(&direct, "lib.ets", DIRECT_INTERSECTION, "a", 2),
        "the alias and the written intersection are one implementation"
    );
    assert_eq!(
        completion_at(&alias, "lib.ets", ALIAS_INTERSECTION, "mkAnd()."),
        completion_at(&direct, "lib.ets", DIRECT_INTERSECTION, "mkAnd()."),
        "including the member order"
    );
}

/// **A cross-file alias expands in the file that wrote it**. The
/// alias and its constituents live in `lib.ets`, the call and the access in
/// `page.ets`; the reference still answers the merged property
/// (`(property) box: BoxA | BoxB`) and one completion item. The expansion is
/// read in the alias's own module, so the constituents' names mean what
/// `lib.ets` means.
///
/// A cross-**module** alias (a library/HSP module behind a package specifier)
/// reaches the same import-binding edge of the one `resolve_group_in` read; the
/// surface has no module-kind branch, so this measured cross-file answer is the
/// behavior. A second-module fixture is not built here (the harness is one
/// module with two files) — registered as a limit rather than claimed.
#[test]
fn a_cross_file_alias_union_reads_the_imported_face() {
    const LIB: &str = "export class BoxA {\n  a: number = 1;\n}\nexport class BoxB {\n  b: number = 2;\n}\nexport class HA {\n  box: BoxA = new BoxA();\n}\nexport class HB {\n  box: BoxB = new BoxB();\n}\nexport type Both = HA | HB;\n";
    const PAGE: &str = "import { Both, HA } from './lib';\nfunction mk(): Both { return new HA(); }\nconst a = mk().box;\nconst b = mk().;\n";
    let project = fixture(&[("lib.ets", LIB), ("page.ets", PAGE)]);
    assert_eq!(
        hover_at(&project, "page.ets", PAGE, "box", 0),
        Some(
            "```ets\nbox: BoxA | BoxB\n```\n\ndeclared at line 7, character 2 in \
             lib.ets\n\ntype: BoxA | BoxB"
                .to_string()
        ),
        "the imported alias folds the constituents declared in lib.ets \
         (reference: `(property) box: BoxA | BoxB`)"
    );
    assert_eq!(
        completion_at(&project, "page.ets", PAGE, "mk()."),
        vec![field("box", "box: BoxA | BoxB")],
        "and completion answers the same one item (reference: one item)"
    );
}

/// **An alias chain inside the bound is read; past it the face fails closed**
/// The reference has no expansion bound and lists `box: Box` for
/// both depths; this layer expands [`MAX_ALIAS_DEPTH`] hops and refuses the
/// ninth, so the deeper chain is a registered false negative with the bound as
/// its reason — never a partial list.
#[test]
fn an_alias_chain_inside_the_bound_reads_and_past_it_fails_closed() {
    fn chain(hops: usize) -> String {
        let mut body = String::from(
            "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\n",
        );
        for index in 0..hops {
            let next = if index + 1 < hops {
                format!("A{}", index + 1)
            } else {
                "Holder".to_string()
            };
            body.push_str(&format!("type A{index} = {next};\n"));
        }
        body.push_str("function f(): A0 { return null!; }\nconst b = f().;\n");
        body
    }
    let inside = chain(8);
    let project = fixture(&[("lib.ets", &inside)]);
    assert_eq!(
        completion_at(&project, "lib.ets", &inside, "f()."),
        vec![field("box", "box: Box")],
        "eight alias hops are inside the bound and expand"
    );
    let past = chain(9);
    let project = fixture(&[("lib.ets", &past)]);
    assert_eq!(
        completion_whole(&project, "lib.ets", &past, "f()."),
        (Vec::new(), false),
        "REGISTERED BOUND: the ninth hop stops at MAX_ALIAS_DEPTH and the face \
         stays incomplete; the reference lists `box: Box` (no bound)"
    );
}

/// **An alias whose union contains an intrinsic (or SDK-shaped) constituent is
/// refused whole**. `string | number` and the SDK's
/// `ResourceStr = string | Resource` share a constituent this surface cannot
/// resolve to a declaration, so — exactly like a written `string | number`
/// union — the face is refused instead of listing the readable
/// constituent's members.
///
/// Measured reference: the intrinsic union lists **three** members
/// (`toString(): string`, `valueOf(): string | number`,
/// `toLocaleString(): string (+2 overloads)`), and the real SDK `ResourceStr`
/// lists **two** (`toString(): string`, `valueOf(): string | Object`). Both are
/// registered false negatives with the reason recorded here.
#[test]
fn an_intrinsic_or_sdk_shaped_alias_union_is_a_registered_boundary() {
    const INTRINSIC: &str = "type NumOrStr = string | number;\nfunction f(): NumOrStr { return ''; }\nconst a = f();\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", INTRINSIC)]);
    assert_eq!(
        completion_whole(&project, "lib.ets", INTRINSIC, "f()."),
        (Vec::new(), false),
        "REGISTERED BOUNDARY: an intrinsic constituent is no declaration this \
         surface resolves, so the alias union is refused whole; the reference \
         lists toString/valueOf/toLocaleString"
    );

    const RESOURCE: &str = "interface Resource {\n  id: number;\n}\ntype ResourceStr = string | Resource;\nfunction f(): ResourceStr { return ''; }\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", RESOURCE)]);
    assert_eq!(
        completion_whole(&project, "lib.ets", RESOURCE, "f()."),
        (Vec::new(), false),
        "REGISTERED BOUNDARY: the SDK's ResourceStr is exactly this shape \
         (`string | Resource`); the reference lists two members, this stage \
         refuses the whole face"
    );
}

/// **A generic object-type alias substitutes its reference arguments** (issue
/// The reference instantiates `Box<number>` and lists `v: number`; the
/// same face is available whether the function returns an object initializer or
/// an untyped value.
///
/// A recursive object-type-literal alias (`type Node = { next: Node; value:
/// number }`) still stays refused because this surface does not model that
/// structural member face; the reference lists both properties.
#[test]
fn a_generic_object_type_alias_substitutes_without_masking_recursive_boundaries() {
    const GENERIC: &str = "type Box<T> = { v: T; read(input: T): T };\nfunction f(): Box<number> { return { v: 1, read(input: number): number { return input; } }; }\nconst a = f().v;\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", GENERIC)]);
    assert_eq!(
        completion_at(&project, "lib.ets", GENERIC, "f()."),
        vec![
            field("v", "v: number"),
            method("read", "read(input: number): number"),
        ],
        "the object initializer and method signature substitute the reference argument"
    );

    const GENERIC_UNPROVEN: &str = "type Box<T> = { v: T; read(input: T): T };\nfunction f(): Box<number> { return null!; }\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", GENERIC_UNPROVEN)]);
    assert_eq!(
        completion_at(&project, "lib.ets", GENERIC_UNPROVEN, "f()."),
        vec![
            field("v", "v: number"),
            method("read", "read(input: number): number"),
        ],
        "the alias expansion substitutes types independently of the function body"
    );

    const GENERIC_CHAIN: &str = "type Box<T> = { v: T; read(input: T): T };\ntype Wrapped<T> = Box<T>;\nfunction f(): Wrapped<number> { return null!; }\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", GENERIC_CHAIN)]);
    assert_eq!(
        completion_at(&project, "lib.ets", GENERIC_CHAIN, "f()."),
        vec![
            field("v", "v: number"),
            method("read", "read(input: number): number"),
        ],
        "bindings survive a generic alias edge"
    );

    const RECURSIVE: &str = "type Node = { next: Node; value: number };\nfunction f(): Node { return null!; }\nconst a = f().next;\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", RECURSIVE)]);
    assert_eq!(
        completion_whole(&project, "lib.ets", RECURSIVE, "f()."),
        (Vec::new(), false),
        "REGISTERED BOUNDARY: object type literals have no member face in this \
         model (pre-existing, not alias-specific); the reference lists `next: \
         Node` and `value: number`"
    );
}

/// **An alias union that does not declare the member answers nothing** (issue
/// the name is dropped from the face exactly as it is for the written
/// union, completion is empty **and complete** (the reference's
/// `isIncomplete: false`), and the access has no hover — the reference answers
/// its error type (`any`) there, which is the rendering boundary already
/// registers for a missing member.
#[test]
fn an_alias_union_without_the_member_answers_nothing() {
    const MISSING: &str = "class Box {\n  run(): number { return 1; }\n}\nclass A {\n  box: Box = new Box();\n}\nclass B {\n  other: number = 1;\n}\ntype Both = A | B;\nfunction f(): Both { return new A(); }\nconst a = f().box;\nconst b = f().;\n";
    let project = fixture(&[("lib.ets", MISSING)]);
    assert_eq!(
        completion_whole(&project, "lib.ets", MISSING, "f()."),
        (Vec::new(), true),
        "completion is the empty whole face (reference: 0 items, incomplete false)"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", MISSING, "box", 1),
        None,
        "REGISTERED BOUNDARY: the access has no hover; the reference answers the \
         error type `any`"
    );
}

/// **An alias to one named body is unchanged**. `type H = Holder`
/// expands to a single named type, which is no operator: hover keeps the
/// historical name-keyed rendering and completion the named type's own member,
/// byte for byte equal to the alias-free control. The reference answers
/// `(property) Holder.box: Box`; the named-receiver rendering convention is
/// 's registered divergence, not an alias one.
#[test]
fn an_alias_to_one_named_body_is_unchanged() {
    const ALIAS: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\ntype H = Holder;\nfunction f(): H { return new Holder(); }\nconst a = f().box;\nconst b = f().;\n";
    const DIRECT: &str = "class Box {\n  run(): number { return 1; }\n}\nclass Holder {\n  box: Box = new Box();\n}\n// alias-free control\nfunction f(): Holder { return new Holder(); }\nconst a = f().box;\nconst b = f().;\n";
    let alias = fixture(&[("lib.ets", ALIAS)]);
    let direct = fixture(&[("lib.ets", DIRECT)]);
    assert_eq!(
        hover_at(&alias, "lib.ets", ALIAS, "box", 1),
        hover_at(&direct, "lib.ets", DIRECT, "box", 1),
        "the alias answers the single named receiver's historical hover"
    );
    assert_eq!(
        completion_at(&alias, "lib.ets", ALIAS, "f()."),
        completion_at(&direct, "lib.ets", DIRECT, "f()."),
        "and the same member"
    );
}

/// **The named face spells an optional member exactly like the union face.**
///
/// The reference answers an optional member of a *named* receiver with the same
/// read-type spelling it uses for a union member (`(property) Holder.box?:
/// Option | undefined`, measured on DevEco `26.0.0.851` in the probe recorded
/// on [`an_optional_member_stays_optional_in_the_union`]). The member face is
/// the one place that spelling is decided, so the named fold and the union fold
/// answer one line: a single-body receiver's member completion states
/// `box?: Option | undefined`, and a non-optional member of the same declaration
/// keeps `shared: Option` — the marker is the declaration's optionality, not a
/// blanket suffix.
///
/// The hover of that same project declaration uses the same qualified
/// `(property)` identity. The SDK case is
/// [`an_sdk_optional_member_states_the_read_type`].
#[test]
fn the_named_face_spells_an_optional_member_like_the_union_face() {
    const TEXT: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option;\n  shared: Option = new Option();\n}\nfunction makeHolder(): Holder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\nconst c: Holder = new Holder();\nconst d = c.;\n";
    let files = [("lib.ets", TEXT)];
    let project = fixture(&files);
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "makeHolder()."),
        vec![
            field("box", "box?: Option | undefined"),
            field("shared", "shared: Option"),
        ],
        "the named fold states the optional member's read type and leaves the \
         non-optional member's declaration line alone"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "c."),
        vec![
            field("box", "box?: Option | undefined"),
            field("shared", "shared: Option"),
        ],
        "the identifier receiver answers the same named face"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 1),
        Some(
            "```ets\n(property) Holder.box?: Option | undefined\n```\n\ndeclared at line \
             4, character 2\n\ntype: undefined | Option"
                .to_string()
        ),
        "the in-file declaration uses the same owner-qualified property headline"
    );
}

/// **An SDK optional member states the read type.** This is the hover-side
/// named face: the declaration lives in the SDK, so hover goes through the
/// shared member face (not the anchor file's own declaration path), and its
/// headline is the read-type spelling the reference gives
/// (`(property) box?: Option | undefined`). Completion states the same line.
///
/// The non-optional `shared` member pins the control: the `?` marker and the
/// `undefined` suffix appear only on a declaration that marks itself optional.
#[test]
fn an_sdk_optional_member_states_the_read_type() {
    let sdk = sdk_fixture(
        "export declare class Option {\n  value?: string;\n}\nexport interface Holder {\n  box?: Option;\n  shared: Option;\n}\nexport declare const holder: Holder;\n",
        "import { holder } from '@ohos.optional';\nconst a = holder.box;\nconst b = holder.;\n",
    );
    let snapshot = sdk.host.snapshot();
    let hovered = hover(&snapshot, &sdk.page, position_of(sdk.page_text, "box", 0))
        .expect("the SDK member is answered");
    let lsp_types::HoverContents::Markup(markup) = hovered.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(
        markup.value,
        "```ets\n(property) Holder.box?: Option | undefined\n```\n\ndeclared at line 4, \
         character 2 in @ohos.optional.d.ts"
            .to_string(),
        "the SDK member's headline is the reference's read-type spelling"
    );
    let items = completion_at_uri(&sdk, "holder.");
    assert_eq!(
        items,
        vec![
            field("box", "box?: Option | undefined"),
            field("shared", "shared: Option"),
        ],
        "and its completion detail is the same line, with the non-optional member \
         as the control"
    );
}

/// **An inherited optional member keeps the marker.** A member both constituents
/// inherit from one base is answered as the union property, and its optionality
/// is the base declaration's: headline and completion state
/// `box?: Option | undefined` exactly as an own member does.
///
/// The `type:` line of this shape is pinned **as it is**, with the reason: an
/// inherited member is not in the anchor file's own member table, so the read
/// comes from the nominal environment (`analysis/infer.rs::nominal_member_ty`),
/// which answers the declaration's own type and does not fold the optional
/// `undefined` (the reference's read is `Option | undefined`). Folding it there
/// would change every consumer of the nominal member type (relations, flow,
/// diagnostics) — 's registered risk — so this stays a separate,
/// pre-existing boundary rather than a claim of convergence.
#[test]
fn an_inherited_optional_member_keeps_the_marker() {
    const TEXT: &str = "class Option {\n  value?: string;\n}\nclass Base {\n  box?: Option;\n}\nclass Holder extends Base {\n}\nclass OtherHolder extends Base {\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", TEXT)]);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 1),
        Some(
            "```ets\nbox?: Option | undefined\n```\n\ndeclared at line 4, character 2 in \
             lib.ets\n\ntype: Option"
                .to_string()
        ),
        "the inherited optional member states the read-type headline; its read line keeps \
         the nominal member type (registered above)"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "makeHolder()."),
        vec![field("box", "box?: Option | undefined")],
        "and completion states the same line"
    );
}

/// **An alias-expanded union, a Unicode member and a same-named shield.** The
/// alias folds through the same union face (`type Both = Holder | OtherHolder`),
/// an optional member whose name is non-ASCII is spelled with the same `?` and
/// `undefined` rules, and a local binding of the same name does not replace the
/// union member at the access.
#[test]
fn an_alias_union_spells_an_optional_member_and_its_unicode_name() {
    const TEXT: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option;\n  名字?: Option;\n}\nclass OtherHolder {\n  box?: Option;\n  名字?: Option;\n}\ntype Both = Holder | OtherHolder;\nfunction makeHolder(): Both { return new Holder(); }\nconst a = makeHolder().box;\nfunction f() {\n  const 名字 = 1;\n  return makeHolder().名字;\n}\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", TEXT)]);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 2),
        Some(
            "```ets\nbox?: Option | undefined\n```\n\ndeclared at line 4, character 2 in \
             lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "the alias-expanded union spells the optional member like the written one"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "makeHolder()."),
        vec![
            field("box", "box?: Option | undefined"),
            field("名字", "名字?: Option | undefined"),
        ],
        "both members, including the Unicode name, carry the marker and read type"
    );
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "名字", 3),
        Some(
            "```ets\n名字?: Option | undefined\n```\n\ndeclared at line 5, character 2 in \
             lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "the shaded access still answers the union member, not the same-named local"
    );
}

/// **An explicit `| undefined` constituent is spelled once.** One constituent
/// declares `box: Option | undefined` (not optional) and the other `box?:
/// Option`: the folded member is optional, its declared constituents are
/// `Option` and `undefined`, and the read type states `undefined` **once** —
/// `box?: Option | undefined`, never `… | undefined | undefined`.
///
/// The fully explicit shape is the control: with `box: Option | undefined` on
/// both constituents (no optional marker anywhere) the member keeps the
/// **declaration** spelling `box: Option | undefined`, byte for byte, as
/// registered it.
#[test]
fn an_explicit_undefined_constituent_is_spelled_once() {
    const MIXED: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box: Option | undefined;\n}\nclass OtherHolder {\n  box?: Option;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", MIXED)]);
    assert_eq!(
        hover_at(&project, "lib.ets", MIXED, "box", 2),
        Some(
            "```ets\nbox?: Option | undefined\n```\n\ndeclared at line 4, character 2 in \
             lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "one optional constituent makes the folded member optional, and the explicit \
         `undefined` is not repeated"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", MIXED, "makeHolder()."),
        vec![field("box", "box?: Option | undefined")],
        "and completion states the same single `undefined`"
    );

    const EXPLICIT: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box: Option | undefined;\n}\nclass OtherHolder {\n  box: Option | undefined;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", EXPLICIT)]);
    assert_eq!(
        completion_at(&project, "lib.ets", EXPLICIT, "makeHolder()."),
        vec![field("box", "box: Option | undefined")],
        "the explicit declaration keeps its own spelling: no `?`, `undefined` once"
    );
}

/// **The `undefined` position is the interned union's own order** — the
/// permanently registered half of 's third deviation.
///
/// Both written orders (`Option | undefined` and `undefined | Option`) intern
/// to **one** `TyId` and render to **one** string, and the two hover forms that
/// can produce that type — an optional `box?: Option` read and an explicit
/// `box: Option | undefined` declaration — show the **same** `type:` line. A
/// per-site spelling for the optional form alone would therefore have to give
/// one interned type two renderings, and the explicit form (which must stay
/// byte-identical) would still read `undefined | Option`.
///
/// Reordering the display instead (`analysis/ty/display.rs`, identity
/// untouched) was **measured**: it flips this file's
/// [`an_explicit_undefined_member_is_a_registered_fail_closed_boundary`] and
/// four pins outside it — `flow_narrowing::the_shared_query_narrows_each_supported_shape`
/// (`expected: "undefined | string"`), its
/// `the_short_circuit_operator_result_types_match_the_reference` and
/// `a_singleton_declared_undefined_accepts_the_write_and_reads_declared`, and
/// `inference::optional_chains_add_undefined` — which is why the reference's
/// `Option | undefined` stays a **permanent** spelling difference on this line.
/// The last three assertions below pin the shared display those other suites
/// read, so the linkage is checkable here: a future reorder cannot keep this
/// test green while claiming the other pins are unrelated.
#[test]
fn the_undefined_position_is_the_interned_union_s_own_order() {
    let types = TyInterner::new();
    let option = types.reference("Option", Vec::new());
    let undefined = types.undefined();
    let written_last = types.union(vec![option, undefined]);
    let written_first = types.union(vec![undefined, option]);
    assert_eq!(
        written_last, written_first,
        "`A | B` and `B | A` are one interned type (the identity contract)"
    );
    assert_eq!(
        types.display(written_first),
        "undefined | Option",
        "the shared display renders the canonical structural-preorder order"
    );
    assert_eq!(
        types.display(written_last),
        types.display(written_first),
        "and one type has one rendering"
    );
    // The same display function the other suites pin: a narrowing result and an
    // optional-chain read are `undefined`-carrying unions too, so any reorder
    // of this order moves their bytes with it.
    let string = types.string();
    assert_eq!(
        types.display(types.union(vec![string, undefined])),
        "undefined | string",
        "flow_narrowing's `undefined | string` case reads this rendering"
    );
    let number = types.number();
    assert_eq!(
        types.display(types.union(vec![number, undefined])),
        "undefined | number",
        "inference's `optional_chains_add_undefined` reads this rendering"
    );
    let class_c = types.reference("C", Vec::new());
    assert_eq!(
        types.display(types.union(vec![class_c, undefined])),
        "undefined | C",
        "flow_narrowing's singleton-declared-undefined read reads this rendering"
    );

    const OPTIONAL: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option;\n}\nclass OtherHolder {\n  box?: Option;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    const EXPLICIT: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box: Option | undefined;\n}\nclass OtherHolder {\n  box: Option | undefined;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let optional = fixture(&[("lib.ets", OPTIONAL)]);
    let explicit = fixture(&[("lib.ets", EXPLICIT)]);
    let optional_hover =
        hover_at(&optional, "lib.ets", OPTIONAL, "box", 2).expect("optional hover");
    let explicit_hover =
        hover_at(&explicit, "lib.ets", EXPLICIT, "box", 2).expect("explicit hover");
    let optional_line = optional_hover
        .rsplit("\n\ntype: ")
        .next()
        .expect("the optional hover states a type line");
    let explicit_line = explicit_hover
        .rsplit("\n\ntype: ")
        .next()
        .expect("the explicit hover states a type line");
    assert_eq!(
        optional_line, "undefined | Option",
        "the optional read renders the interned order"
    );
    assert_eq!(
        optional_line, explicit_line,
        "the optional read and the explicit declaration are the same interned type, so \
         they cannot be spelled differently without splitting that identity"
    );
}

/// **An optional callable-typed member is parenthesized before `undefined`.**
/// A function type binds looser than `|`, so `onClick?: (event: Option) =>
/// void | undefined` would read as a function returning `void | undefined`; the
/// reference states `(property) onClick?: ((event: Option) => void) |
/// undefined`, and this face wraps the declared constituent exactly where
/// [`render_operator_constituent`](crate::analysis::sdk_surface) wraps it inside
/// any other union.
///
/// The named face keeps the declaration's own parameter names (the written
/// annotation is its display text); the union face renders the modelled
/// function type, which carries parameter **types** only — the same difference
/// the two faces have for every non-optional callable-typed member. The
/// non-optional control pins that spelling unchanged.
#[test]
fn an_optional_callable_member_is_parenthesized_before_undefined() {
    const NAMED: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  onClick?: (event: Option) => void;\n  onDone: (event: Option) => void;\n}\nfunction makeHolder(): Holder { return new Holder(); }\nconst a = makeHolder().onClick;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", NAMED)]);
    assert_eq!(
        completion_at(&project, "lib.ets", NAMED, "makeHolder()."),
        vec![
            field("onClick", "onClick?: ((event: Option) => void) | undefined"),
            field("onDone", "onDone: (event: Option) => void"),
        ],
        "the optional callable is parenthesized before `undefined`; the non-optional \
         control keeps the declaration's spelling"
    );

    const UNION: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  onClick?: (event: Option) => void;\n}\nclass OtherHolder {\n  onClick?: (event: Option) => void;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().onClick;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", UNION)]);
    assert_eq!(
        hover_at(&project, "lib.ets", UNION, "onClick", 2),
        Some(
            "```ets\nonClick?: ((Option) => void) | undefined\n```\n\ndeclared at line 4, \
             character 2 in lib.ets\n\ntype: undefined | ((Option) => void)"
                .to_string()
        ),
        "the union face parenthesizes the folded callable constituent too"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", UNION, "makeHolder()."),
        vec![field("onClick", "onClick?: ((Option) => void) | undefined")],
        "and its completion states the same line"
    );
}

/// **An explicit `undefined` is not repeated, whatever the spacing.** The
/// constituent check reads the modelled type, not the rendered text, so a
/// declaration written `box?: Option|undefined` is spelled `box?: Option |
/// undefined` on the union face (structured render) and `box?: Option|undefined`
/// on the named face (the declaration's own text), never `… | undefined |
/// undefined`.
#[test]
fn an_explicit_undefined_spelling_without_spaces_is_not_repeated() {
    const UNION: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option|undefined;\n}\nclass OtherHolder {\n  box?: Option|undefined;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", UNION)]);
    assert_eq!(
        hover_at(&project, "lib.ets", UNION, "box", 2),
        Some(
            "```ets\nbox?: Option | undefined\n```\n\ndeclared at line 4, character 2 in \
             lib.ets\n\ntype: undefined | Option"
                .to_string()
        ),
        "the union fold states one `undefined`"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", UNION, "makeHolder()."),
        vec![field("box", "box?: Option | undefined")],
        "and completion states one `undefined`"
    );

    const NAMED: &str = "class Option {\n  value?: string;\n}\nclass Holder {\n  box?: Option|undefined;\n}\nfunction makeHolder(): Holder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", NAMED)]);
    assert_eq!(
        completion_at(&project, "lib.ets", NAMED, "makeHolder()."),
        vec![field("box", "box?: Option|undefined")],
        "the named face keeps the declaration's spacing and still states one `undefined`"
    );
}

/// **A constituent that is itself a union folds into one union.**
/// `Holder.box: A | B` beside `OtherHolder.box: A` is the union `A | B`, not
/// `A | B | A`: the fold flattens each constituent's own union before
/// de-duplicating, and the hover, completion and read line all state one
/// spelling.
#[test]
fn a_nested_union_constituent_folds_into_one_union() {
    const TEXT: &str = "class A {\n  run(): number { return 1; }\n}\nclass B {\n  run(): number { return 2; }\n}\nclass Holder {\n  box: A | B;\n}\nclass OtherHolder {\n  box: A;\n}\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box;\nconst b = makeHolder().;\n";
    let project = fixture(&[("lib.ets", TEXT)]);
    assert_eq!(
        hover_at(&project, "lib.ets", TEXT, "box", 2),
        Some(
            "```ets\nbox: A | B\n```\n\ndeclared at line 7, character 2 in lib.ets\n\ntype: A | B"
                .to_string()
        ),
        "the nested union is flattened and de-duplicated, not repeated"
    );
    assert_eq!(
        completion_at(&project, "lib.ets", TEXT, "makeHolder()."),
        vec![field("box", "box: A | B")],
        "and completion states the same single union"
    );
}
