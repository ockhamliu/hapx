//! `this`-receiver member chains: completion through a member of the enclosing
//! type, and navigation from a `this` member inside a deeply nested ArkUI
//! component tree.
//!
//! Two defects share this contract (, ):
//!
//! * a member request on `this.sampleItem.` was refused before resolution: the
//!   receiver builder assembled `this.sampleItem` and then applied the
//!   reserved-word filter to its **head**, so `this` — a reserved word, and the
//!   one receiver that legitimately starts a member chain — answered
//!   `Context::Member(None)` and no member list at all;
//! * the `this` receiver proof walks outward one enclosing group at a time and
//!   stops after a fixed number of steps. Every ArkUI container is a
//!   transparent group the walk must pass, so a page whose component tree nests
//!   a few levels below `build()` (the reported page nests
//!   `Row > NavDestination > Column > List > ListItem > Row`) exhausted the
//!   budget before reaching the enclosing method, and `this.idCard` inside the
//!   `onChange` arrow answered nothing.
//!
//! The fixtures are hermetic: one in-memory document for the local cases, and a
//! temporary project on a `tempfile` directory for the cross-file member type.
//! Nothing reads an installed SDK or a user project, and every assertion is an
//! exact label list or UTF-16 range.
//!
//! Coverage per the repository test contract:
//! * success — same-file and cross-file member types, ArkUI `build()` and
//!   callback paths, plain classes, nested chains, optional access, reads and
//!   writes in the reported `onChange` arrow;
//! * boundary — string-concatenation context from the report, empty and partial
//!   prefixes, UTF-16 columns behind wide text, a same-named parameter, the
//!   source-order answer, deep nesting beyond the reported shape;
//! * failure — an unknown member, an unresolved annotation, a non-`this`
//!   reserved receiver, a plain function's dynamic `this`, a nested class's own
//!   `this`, and a tree deeper than the walk's bound all keep the unknown
//!   instead of inventing a target;
//! * cleanup/freshness — repeated queries are identical and a snapshot keeps
//!   answering the text it froze after a newer snapshot exists.

use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, position_at, range_of};
use arkts_lsp_test_support::snapshot::{empty_project, snapshot_for};

const URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";
const DIGEST: &str = "this-receiver-member-chain";

/// The member type the reported page imports from another module.
const ITEM_MODEL: &str =
    "export class SampleItem {\n  price: number = 0;\n  label: string = '';\n}\n";

// ------------------------------------------------------- completion fixtures

/// The reported `this.sampleItem.price` line: a `Text` call in an ArkUI
/// `build()` whose receiver is a member of the enclosing struct.
fn page_sample_item(caret: &str) -> String {
    format!(
        "class SampleItem {{\n  price: number = 0;\n  label: string = '';\n}}\n\
         @Entry\n@Component\nstruct PageSampleItem {{\n  \
         @State sampleItem: SampleItem = new SampleItem();\n  build() {{\n    Column() {{\n      \
         Text('￥' + this.sampleItem.{caret})\n    }}\n  }}\n}}\n"
    )
}

/// A plain (non-ArkUI) class whose method reads a member of another class.
const PLAIN_CLASS: &str = "class Holder {\n  price: number = 0;\n}\n\
class Plain {\n  private held: Holder = new Holder();\n  read(): void {\n    this.held.|\n  }\n}\n";

/// The completion answer at the inline `|` of `source` over one in-memory
/// document with no SDK: the reported environment's minimum.
struct Answer {
    labels: Vec<String>,
    complete: bool,
}

impl Answer {
    fn wants(&self, expected: &[&str]) {
        assert_eq!(self.labels, expected, "the answer's labels and order");
    }
}

fn split_caret(source: &str) -> (String, usize) {
    let offset = source.find('|').expect("the caret marker");
    (source.replacen('|', "", 1), offset)
}

fn answer_at(snapshot: &AnalysisSnapshot, uri: &str, text: &str, offset: usize) -> Answer {
    let outcome = completion_outcome(snapshot, uri, position_at(text, offset));
    Answer {
        labels: outcome.items.into_iter().map(|item| item.label).collect(),
        complete: outcome.complete,
    }
}

fn answer_in(source: &str) -> Answer {
    let (text, offset) = split_caret(source);
    answer_at(
        &snapshot_for(empty_project(DIGEST), URI, &text),
        URI,
        &text,
        offset,
    )
}

/// A temporary project with one module whose page is `page`. The model file is
/// written only when `model` is `Some`, so a missing import is the same
/// fixture with the file absent.
struct ImportedProject {
    /// Owns the temporary directory for the snapshot's lifetime (RAII).
    _temp: tempfile::TempDir,
    snapshot: AnalysisSnapshot,
    uri: String,
}

fn imported_project(page: &str, model: Option<&str>) -> ImportedProject {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("create pages");
    if let Some(model) = model {
        std::fs::create_dir_all(ets.join("model")).expect("create model");
        std::fs::write(ets.join("model/SampleModelData.ts"), model).expect("write model");
    }
    let page_path = ets.join("pages/Index.ets");
    std::fs::write(&page_path, page).expect("write page");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: ets,
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: DIGEST.to_string(),
    });
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.preload_project();
    let uri = path_to_uri(&page_path);
    host.open(Document::from_path(uri.clone(), &page_path, 1, page));
    ImportedProject {
        _temp: temp,
        snapshot: host.snapshot(),
        uri,
    }
}

/// The completion answer at the inline `|` of the imported page.
fn imported_page_answer(caret: &str, model: Option<&str>) -> Answer {
    let source = format!(
        "import {{ SampleItem }} from '../model/SampleModelData';\n\
         @Entry\n@Component\nstruct PageSampleItem {{\n  \
         @State sampleItem: SampleItem = new SampleItem();\n  build() {{\n    Column() {{\n      \
         Text('￥' + this.sampleItem.{caret})\n    }}\n  }}\n}}\n"
    );
    let (text, offset) = split_caret(&source);
    let project = imported_project(&text, model);
    answer_at(&project.snapshot, &project.uri, &text, offset)
}

// ------------------------------------------------------ navigation fixtures

/// The reported page shape, minimized: the deep component tree is what the
/// `this` walk must cross before it reaches the struct's `build()`.
const REGISTER_VIEW: &str = "\
@Entry
@Component
struct RegisterView {
  @State idCard: string = ''

  build() {
    Row() {
      NavDestination() {
        Column() {
          List() {
            ListItem() {
              Row() {
                Row() {
                  Text('身份证号')
                }
                .width(80)

                TextInput({ placeholder: '身份证号', text: this.idCard })
                  .textBgColorStyle()
                  .layoutWeight(1)
                  .onChange((value: string) => {
                    this.idCard = value
                  })
              }
              .listItemStyle()
              .justifyContent(FlexAlign.SpaceBetween)
            }
            .width('100%')
          }
        }
      }
    }
  }
}
";

/// The definition under `needle` occurrence `occurrence`, `delta` bytes into
/// the token (`0` is its start, the token length is its right boundary).
fn definition_at(
    source: &str,
    needle: &str,
    occurrence: usize,
    delta: usize,
) -> Option<lsp_types::Location> {
    let offset = offset_of(source, needle, occurrence) + delta;
    let snapshot = snapshot_for(empty_project(DIGEST), URI, source);
    definition(&snapshot, URI, position_at(source, offset))
}

/// The whole-word `idCard` declaration of the reported fixture.
fn id_card_declaration(source: &str) -> lsp_types::Location {
    lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(source, "idCard", 0),
    }
}

// ------------------------------------------------------------ success

#[test]
fn a_this_member_chain_completes_the_members_of_its_declared_type() {
    // The reported line, in the same file: `this.sampleItem.` answers the
    // members of `SampleItem`, not an empty list.
    let answer = answer_in(&page_sample_item("|"));
    answer.wants(&["price: number", "label: string"]);
    assert!(answer.complete, "a same-file class is fully declared");

    // A plain class method asks the same question without any ArkUI construct.
    answer_in(PLAIN_CLASS).wants(&["price: number"]);
}

#[test]
fn a_partial_prefix_filters_the_member_list_to_the_typed_word() {
    // The client replaces the word under the caret, so the answer for `pr` is
    // exactly the member that word prefixes.
    answer_in(&page_sample_item("pr|")).wants(&["price: number"]);
    // Empty prefix: the whole member list, in declaration order.
    answer_in(&page_sample_item("|")).wants(&["price: number", "label: string"]);
}

#[test]
fn a_this_member_chain_in_a_callback_answers_the_same_members() {
    // The request is not special to `build()`: the same chain inside an
    // `onClick` arrow answers the same list.
    let source = "class SampleItem {\n  price: number = 0;\n}\n\
@Entry\n@Component\nstruct PageSampleItem {\n  \
@State sampleItem: SampleItem = new SampleItem();\n  build() {\n    Column() {\n      \
Button('x').onClick(() => {\n        Text('￥' + this.sampleItem.|)\n      })\n    }\n  }\n}\n";
    answer_in(source).wants(&["price: number"]);
}

#[test]
fn a_cross_file_member_type_is_resolved_through_the_module_graph() {
    // The reported project imports `SampleItem` from a `.ts` file; the field's
    // declared type is published by the other module, not local.
    let answer = imported_page_answer("|", Some(ITEM_MODEL));
    answer.wants(&["price: number", "label: string"]);
    assert!(answer.complete, "the published project surface is complete");
    imported_page_answer("pr|", Some(ITEM_MODEL)).wants(&["price: number"]);
}

#[test]
fn a_nested_and_optional_this_chain_reaches_the_final_member_type() {
    let nested = "class Inner {\n  price: number = 0;\n}\n\
class Outer {\n  inner: Inner = new Inner();\n}\n\
@Entry\n@Component\nstruct Page {\n  @State outer: Outer = new Outer();\n  build() {\n    \
Column() {\n      Text(this.outer.inner.|)\n    }\n  }\n}\n";
    answer_in(nested).wants(&["price: number"]);

    let optional = "class SampleItem {\n  price: number = 0;\n}\n\
@Entry\n@Component\nstruct Page {\n  @State sampleItem: SampleItem = new SampleItem();\n  \
build() {\n    Column() {\n      Text(this.sampleItem?.|)\n    }\n  }\n}\n";
    answer_in(optional).wants(&["price: number"]);
}

#[test]
fn utf16_columns_behind_wide_text_keep_the_answer() {
    // A full-width `￥` and two CJK characters sit before the chain on the same
    // line, so the caret's UTF-16 column and its byte column differ.
    let source = "class SampleItem {\n  price: number = 0;\n}\n\
@Entry\n@Component\nstruct Page {\n  @State sampleItem: SampleItem = new SampleItem();\n  \
build() {\n    Column() {\n      Text('图标😀' + this.sampleItem.|)\n    }\n  }\n}\n";
    answer_in(source).wants(&["price: number"]);
}

// ------------------------------------------------------------ failure

#[test]
fn unknown_members_and_unresolved_types_answer_no_candidate() {
    // A member the enclosing type does not declare: no candidate, no scope
    // keyword leak.
    let unknown = "class SampleItem {\n  price: number = 0;\n}\n\
@Entry\n@Component\nstruct Page {\n  @State sampleItem: SampleItem = new SampleItem();\n  \
build() {\n    Column() {\n      Text(this.nothing.|)\n    }\n  }\n}\n";
    let answer = answer_in(unknown);
    assert!(answer.labels.is_empty(), "{:?}", answer.labels);

    // The field's declared type is absent from the project: the member read
    // resolves to no declaration and stays empty.
    let unresolved = imported_page_answer("|", None);
    assert!(unresolved.labels.is_empty(), "{:?}", unresolved.labels);
}

#[test]
fn a_non_this_reserved_receiver_and_a_nameless_type_keep_the_unknown() {
    // Another reserved word is still no receiver: the request stays a member
    // request with no target and never falls back to the keyword list.
    let keyword = "class K {\n  m(): void {\n    const value = null.|;\n  }\n}\n";
    let answer = answer_in(keyword);
    assert!(answer.labels.is_empty(), "{:?}", answer.labels);
    assert!(
        !answer.labels.iter().any(|label| label == "abstract"),
        "the member request must not answer scope keywords"
    );

    // An anonymous class expression declares no name the member read could be
    // resolved through.
    let anonymous = "class SampleItem {\n  price: number = 0;\n}\n\
const page = class {\n  detail: SampleItem = new SampleItem();\n  \
read(): void {\n    this.detail.|;\n  }\n};\n";
    let answer = answer_in(anonymous);
    assert!(answer.labels.is_empty(), "{:?}", answer.labels);
}

#[test]
fn the_bare_this_receiver_and_a_written_namespace_chain_keep_their_answer() {
    // The negative controls: the existing `this.` and `<Namespace>.<Type>.`
    // member answers are unchanged by the chain support.
    answer_in("class K {\n  m(): void {\n    this.|\n  }\n}\n").wants(&["m(): void"]);

    let namespace = "namespace ns {\n  export class Box {\n    price: number = 0;\n  }\n}\n\
const box = ns.Box.|;\n";
    answer_in(namespace).wants(&["price: number"]);
}

#[test]
fn a_closed_or_edited_document_never_answers_stale_members() {
    let mut host = AnalysisHost::new(empty_project(DIGEST), Arc::new(SdkModel::empty()));
    let first = page_sample_item("|");
    let (text, offset) = split_caret(&first);
    host.open(Document::new(URI, 1, &text));
    let position = position_at(&text, offset);
    assert_eq!(
        completion_outcome(&host.snapshot(), URI, position)
            .items
            .into_iter()
            .map(|item| item.label)
            .collect::<Vec<_>>(),
        ["price: number", "label: string"]
    );

    // A closed document has no text to answer from: no stale candidate list.
    assert!(host.close(URI));
    let closed = host.snapshot();
    assert!(
        completion_outcome(&closed, URI, position).items.is_empty(),
        "a closed document answers nothing"
    );

    // Reopening an edited document answers its new member set, not the old one.
    let edited = "class Other {\n  cost: number = 0;\n}\n\
@Entry\n@Component\nstruct PageSampleItem {\n  \
@State sampleItem: Other = new Other();\n  build() {\n    Column() {\n      \
Text('￥' + this.sampleItem.|)\n    }\n  }\n}\n";
    let (edited, offset) = split_caret(edited);
    host.open(Document::new(URI, 2, &edited));
    let reopened = host.snapshot();
    assert_eq!(
        completion_outcome(&reopened, URI, position_at(&edited, offset))
            .items
            .into_iter()
            .map(|item| item.label)
            .collect::<Vec<_>>(),
        ["cost: number"]
    );
}

// ------------------------------------------------------------ success

#[test]
fn the_reported_deep_arkui_tree_resolves_the_write_at_both_caret_boundaries() {
    let source = REGISTER_VIEW;
    let expected = id_card_declaration(source);
    // The reported zero-based positions: inside the word and at its right
    // boundary (word end) both name the same declaration.
    for delta in [2usize, 6] {
        let found = definition_at(source, "idCard", 2, delta);
        assert_eq!(found, Some(expected.clone()), "delta {delta}");
    }
}

#[test]
fn reads_and_writes_in_the_same_arrow_resolve_to_the_same_declaration() {
    let source = REGISTER_VIEW;
    let expected = id_card_declaration(source);
    // `text: this.idCard` in the TextInput argument and the write in the arrow
    // are one symbol with the declaration.
    for occurrence in [1usize, 2] {
        let found = definition_at(source, "idCard", occurrence, 2);
        assert_eq!(found, Some(expected.clone()), "occurrence {occurrence}");
    }

    // A read on a line that starts behind CJK text exercises the UTF-16
    // columns of the request as well.
    let unicode = source.replacen(
        "                    this.idCard = value",
        "                    const 身份证 = this.idCard",
        1,
    );
    let expected = id_card_declaration(&unicode);
    let read = offset_of(&unicode, "idCard", 2) + 2;
    let snapshot = snapshot_for(empty_project(DIGEST), URI, &unicode);
    assert_eq!(
        definition(&snapshot, URI, position_at(&unicode, read)),
        Some(expected)
    );
}

#[test]
fn references_and_highlight_span_the_deep_arrow() {
    let source = REGISTER_VIEW;
    let snapshot = snapshot_for(empty_project(DIGEST), URI, source);
    let at = |occurrence: usize| position_at(source, offset_of(source, "idCard", occurrence) + 2);

    // Declaration, the TextInput read and the arrow write: the deep tree no
    // longer hides the use from the occurrence axis.
    let from_declaration = references(&snapshot, URI, at(0), true);
    assert_eq!(
        from_declaration.len(),
        3,
        "declaration and both uses: {from_declaration:?}"
    );
    let from_use = references(&snapshot, URI, at(2), true);
    assert_eq!(from_use, from_declaration);

    let highlights = document_highlight(&snapshot, URI, at(0));
    assert_eq!(
        highlights.len(),
        3,
        "the same three occurrences: {highlights:?}"
    );

    // Rename shares the occurrence set: every one of the three is rewritten,
    // so the deep arrow cannot be left with a stale spelling.
    let edit = rename(&snapshot, URI, at(0), "cardNo")
        .expect("the member renames")
        .expect("a member rename answers edits");
    let uri: lsp_types::Uri = URI.parse().expect("valid URI");
    let edits = edit.changes.and_then(|mut changes| changes.remove(&uri));
    assert_eq!(
        edits.map(|edits| edits.len()),
        Some(3),
        "declaration and both uses are rewritten"
    );
}

#[test]
fn a_shallow_arrow_and_an_extension_chain_keep_the_same_owner() {
    // Negative control: the same request in a shallow tree already resolved.
    let shallow = "@Entry\n@Component\nstruct RegisterView {\n  @State idCard: string = ''\n\n  \
build() {\n    Column() {\n      TextInput({ placeholder: 'x' })\n        \
.onChange((value: string) => {\n          this.idCard = value\n        })\n    }\n  }\n}\n";
    let expected = lsp_types::Location {
        uri: URI.parse().expect("valid URI"),
        range: range_of(shallow, "idCard", 0),
    };
    assert_eq!(
        definition_at(shallow, "idCard", 1, 2),
        Some(expected.clone())
    );

    // A chain of extension methods between the component and `onChange`
    // (`textBgColorStyle`, `layoutWeight` in the report) moves no group: the
    // owner is unchanged.
    let extension = shallow.replacen(
        "TextInput({ placeholder: 'x' })",
        "TextInput({ placeholder: 'x' })\n        .textBgColorStyle()\n        .layoutWeight(1)",
        1,
    );
    assert_eq!(definition_at(&extension, "idCard", 1, 2), Some(expected));
}

// ------------------------------------------------------------ boundary

#[test]
fn a_same_named_parameter_does_not_steal_the_member() {
    // The arrow parameter shares the field's spelling: `this.idCard` must stay
    // the member, never the parameter. (The bare name's own binding is the
    // scope axis, not this contract.)
    let source = REGISTER_VIEW.replacen(
        ".onChange((value: string) => {",
        ".onChange((idCard: string) => {",
        1,
    );
    let source = source.replacen("this.idCard = value", "this.idCard = idCard", 1);

    let member = definition_at(&source, "idCard", 3, 2);
    assert_eq!(member, Some(id_card_declaration(&source)));
    assert_ne!(
        member,
        Some(lsp_types::Location {
            uri: URI.parse().expect("valid URI"),
            range: range_of(&source, "idCard", 2),
        }),
        "the member use must not bind the parameter"
    );
}

#[test]
fn a_plain_function_this_is_not_the_enclosing_struct() {
    // An ordinary function expression binds its own dynamic `this`; answering
    // the struct's field would be a wrong identity.
    let source = REGISTER_VIEW.replacen(
        ".onChange((value: string) => {",
        ".onChange(function (value: string) {",
        1,
    );
    assert_eq!(definition_at(&source, "idCard", 2, 2), None);
}

#[test]
fn another_body_with_the_same_member_name_is_not_confused() {
    // A second class declaring the same name owns its own `this`: the walk
    // decides by the innermost type body, not by the first same-named field.
    let helper = "\nclass Helper {\n  idCard: string = ''\n  update(): void {\n    this.idCard = ''\n  }\n}\n";
    let source = format!("{REGISTER_VIEW}{helper}");
    assert_eq!(
        definition_at(&source, "idCard", 4, 2),
        Some(lsp_types::Location {
            uri: URI.parse().expect("valid URI"),
            range: range_of(&source, "idCard", 3),
        }),
        "the helper's `this` binds the helper's own member"
    );
    // The struct's own write still names the struct's field.
    assert_eq!(
        definition_at(&source, "idCard", 2, 2),
        Some(id_card_declaration(&source))
    );
}

#[test]
fn a_block_scoped_class_resolves_its_own_member() {
    let inner = concat!(
        "                    class Inner {\n",
        "                      idCard: string = ''\n",
        "                      update(): void {\n",
        "                        this.idCard = ''\n",
        "                      }\n",
        "                    }\n",
        "                    this.idCard = value",
    );
    let source = REGISTER_VIEW.replacen("                    this.idCard = value", inner, 1);
    assert_eq!(
        definition_at(&source, "idCard", 3, 2),
        Some(lsp_types::Location {
            uri: URI.parse().expect("valid URI"),
            range: range_of(&source, "idCard", 2),
        }),
    );
    // The outer write still names the struct's field.
    assert_eq!(
        definition_at(&source, "idCard", 4, 2),
        Some(id_card_declaration(&source))
    );
}

#[test]
fn a_tree_deeper_than_the_walk_bound_keeps_the_unknown() {
    // The ancestor walk is bounded; past the bound it refuses instead of
    // guessing an owner. The tree is far deeper than a representative page, so no
    // candidate declaration may answer.
    let mut open = String::new();
    let mut close = String::new();
    for _ in 0..96 {
        open.push_str("      Row() {\n");
        close.push_str("      }\n");
    }
    let source = format!(
        "@Entry\n@Component\nstruct View {{\n  @State idCard: string = ''\n  \
         build() {{\n    Column() {{\n{open}      TextInput({{}})\n        \
         .onChange((value: string) => {{\n          this.idCard = value\n        }})\n{close}    \
         }}\n  }}\n}}\n"
    );
    assert_eq!(definition_at(&source, "idCard", 1, 2), None);
}

// ------------------------------------------------------------ cleanup

#[test]
fn repeated_queries_agree_and_a_frozen_snapshot_keeps_its_text() {
    let source = REGISTER_VIEW;
    let expected = id_card_declaration(source);
    let snapshot = snapshot_for(empty_project(DIGEST), URI, source);
    let position = position_at(source, offset_of(source, "idCard", 2) + 2);
    let first = definition(&snapshot, URI, position);
    let second = definition(&snapshot, URI, position);
    assert_eq!(first, second, "the same query answers identically");
    assert_eq!(first, Some(expected.clone()));

    // A later snapshot of an edited document does not rewrite the older one:
    // the old snapshot still binds `idCard`, the new one answers no stale
    // identity for the old spelling.
    let edited = source.replacen("idCard", "cardNo", 3);
    let newer = snapshot_for(empty_project(DIGEST), URI, &edited);
    assert_eq!(
        definition(&newer, URI, position),
        Some(lsp_types::Location {
            uri: URI.parse().expect("valid URI"),
            range: range_of(&edited, "cardNo", 0),
        }),
        "the edited document binds the renamed declaration"
    );
    assert_eq!(
        definition(&snapshot, URI, position),
        Some(expected),
        "the frozen snapshot is unaffected by the newer one"
    );
}

#[test]
fn closing_and_reopening_the_document_answers_from_the_current_text() {
    let mut host = AnalysisHost::new(empty_project(DIGEST), Arc::new(SdkModel::empty()));
    host.open(Document::new(URI, 1, REGISTER_VIEW));
    let position = position_at(REGISTER_VIEW, offset_of(REGISTER_VIEW, "idCard", 2) + 2);
    let expected = id_card_declaration(REGISTER_VIEW);
    assert_eq!(definition(&host.snapshot(), URI, position), Some(expected));

    // A closed overlay leaves no text to bind against.
    assert!(host.close(URI));
    assert_eq!(definition(&host.snapshot(), URI, position), None);

    // Reopening the edited text answers the renamed member at the same offset
    // (`idCard` and `cardNo` are the same length), never the old identity.
    let edited = REGISTER_VIEW.replacen("idCard", "cardNo", 3);
    host.open(Document::new(URI, 2, &edited));
    assert_eq!(
        definition(&host.snapshot(), URI, position),
        Some(lsp_types::Location {
            uri: URI.parse().expect("valid URI"),
            range: range_of(&edited, "cardNo", 0),
        })
    );
}

#[test]
fn a_cancelled_request_answers_nothing_and_leaves_no_state() {
    // The token-level walk keeps no cross-request state, so a cancelled
    // snapshot has nothing to clean: it answers nothing, and a later snapshot
    // of the same text is unaffected by the cancelled one.
    let (text, offset) = split_caret(&page_sample_item("|"));
    let position = position_at(&text, offset);
    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    let cancelled = snapshot_for(empty_project(DIGEST), URI, &text).with_cancellation(token);
    assert!(cancelled.cancelled());
    assert!(
        completion_outcome(&cancelled, URI, position)
            .items
            .is_empty(),
        "a cancelled request answers no candidate"
    );

    let fresh = snapshot_for(empty_project(DIGEST), URI, &text);
    assert_eq!(
        completion_outcome(&fresh, URI, position)
            .items
            .into_iter()
            .map(|item| item.label)
            .collect::<Vec<_>>(),
        ["price: number", "label: string"],
        "a later request answers the same text normally"
    );
}
