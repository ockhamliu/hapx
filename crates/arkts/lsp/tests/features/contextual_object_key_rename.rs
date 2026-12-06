//! Rename/references over **contextual object literal keys**.
//!
//! A class-typed object literal's key (`const value: Count = { payment: 0 }`,
//! `this.value = { payment: 1 }`) spells the class's member, not a property of
//! an inferred literal shape. The navigation core reads the literal's **written
//! context** — the declarator/parameter annotation, or the assignment target's
//! own declared type — resolves it to a type body (through aliases, in this file
//! or another), and classifies the key as a spelling of the member found there.
//!
//! The tests pin both directions the rule must keep honest:
//!
//! * inclusion — the key joins the member's occurrences and edit set, from the
//!   declaration, from a read and from the key itself, in the declaring file and
//!   in an importing one, with the applied edit leaving no stale key;
//! * refusal — a written context that may be the member's body but cannot be
//!   pinned (a union, a destructuring declaration's annotation, a cyclic alias)
//!   refuses the whole rename rather than answering a partial edit; a context
//!   that proves another body, a neutral type or no type at all stays out of
//!   the set;
//! * identity — the nearest declaration owns the key: a subclass override
//!   excludes the key from the base member's set, and the
//!   caret, references and rename agree on that one member;
//! * boundaries — only a literal that is the initializer value carries the
//!   annotation (`.member`, `as`/`satisfies` are other contexts), and quoted
//!   or statically-computed keys are the same spelling as identifier keys.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{RenameError, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, range_of};

// ---------------------------------------------------------------- fixture

struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new(modules: &[ModuleSpec]) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let models: Vec<ModuleModel> = modules
            .iter()
            .map(|spec| ModuleModel {
                name: spec.name.to_string(),
                root: root.join(spec.dir),
                source_root: root.join(spec.source_root),
                language: arkts_lsp::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            })
            .collect();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: models,
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "contextual-object-key".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    fn edit(&mut self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        std::fs::write(&path, text).expect("write file");
        let uri = path_to_uri(&path);
        let version = self
            .host
            .document(&uri)
            .map(|state| state.doc.version() + 1)
            .unwrap_or(1);
        self.host
            .change(
                &uri,
                version,
                &[lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            )
            .expect("apply change");
    }

    fn write(&self, rel: &str, text: &str) -> std::path::PathBuf {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    fn snapshot(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture's source root is the project: {:?}",
            self.host.input_completeness()
        );
        self.host.snapshot()
    }
}

struct ModuleSpec {
    name: &'static str,
    dir: &'static str,
    source_root: &'static str,
}

impl ModuleSpec {
    fn module(name: &'static str, dir: &'static str) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
        }
    }
}

// ---------------------------------------------------------------- helpers

/// Apply a workspace edit to the fixture's texts, returning the new text per
/// URI. The ranges are UTF-16 columns, applied right-to-left per document so
/// earlier edits do not shift later ones.
fn apply(edit: lsp_types::WorkspaceEdit, sources: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = sources
        .iter()
        .map(|(uri, text)| ((*uri).to_string(), (*text).to_string()))
        .collect();
    let groups: Vec<(String, Vec<lsp_types::TextEdit>)> = edit
        .changes
        .map(|changes| {
            changes
                .into_iter()
                .map(|(uri, edits)| (uri.as_str().to_string(), edits))
                .collect()
        })
        .unwrap_or_default();
    for (key, mut edits) in groups {
        let Some(source) = out.get(&key).cloned() else {
            panic!("edit targets an unknown document: {key}");
        };
        let index = arkts_lsp::text::LineIndex::new(&source);
        // Offsets in bytes, from the UTF-16 positions the protocol carries.
        let mut spans: Vec<(usize, usize, String)> = edits
            .drain(..)
            .map(|edit| {
                let start = u32::from(index.offset(&source, edit.range.start)) as usize;
                let end = u32::from(index.offset(&source, edit.range.end)) as usize;
                (start, end, edit.new_text)
            })
            .collect();
        spans.sort_by_key(|(start, _, _)| *start);
        let mut text = source;
        for (start, end, new_text) in spans.into_iter().rev() {
            text.replace_range(start..end, &new_text);
        }
        out.insert(key, text);
    }
    out
}

// ---------------------------------------------------------------------------
// Success: the declaring file, an importer, and the key itself
// ---------------------------------------------------------------------------

const MODELS: &str = "export class Count {\n  payment: number = 0;\n  sale: number = 0;\n}\n";
const VIEW: &str = "import { Count } from './models';\nconst value: Count = { payment: 0, sale: 0 };\nconst total = value.payment;\n";

#[test]
fn array_element_keys_share_their_written_member_identity() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let models_text = "export class Item { title: string = ''; }\n\
                       export class Group { items: Item[] = []; }\n";
    let view_text = "import { Item, Group } from './models';\n\
                     const direct: Item[] = [{ title: 'direct' }];\n\
                     const nested: Group[] = [{ \"items\": [{ \"title\": 'nested' }] }];\n\
                     const inferred = [{ title: 'unrelated' }];\n\
                     const subexpression: string[] = [{ title: 'expression' }.title];\n";
    let models = project.open("entry/src/main/ets/models.ets", models_text);
    let view = project.open("entry/src/main/ets/view.ets", view_text);
    let snapshot = project.snapshot();
    let declaration = range_of(models_text, "title", 0);
    assert_eq!(
        definition(&snapshot, &view, position_of(view_text, "items", 0)),
        Some(lsp_types::Location {
            uri: models.parse().expect("valid uri"),
            range: range_of(models_text, "items", 0),
        }),
    );
    for occurrence in 0..2 {
        assert_eq!(
            definition(
                &snapshot,
                &view,
                position_of(view_text, "title", occurrence)
            ),
            Some(lsp_types::Location {
                uri: models.parse().expect("valid uri"),
                range: declaration,
            }),
            "array key {occurrence}"
        );
    }
    let occurrences = references(
        &snapshot,
        &models,
        position_of(models_text, "title", 0),
        false,
    );
    let expected = (0..2)
        .map(|occurrence| lsp_types::Location {
            uri: view.parse().expect("valid uri"),
            range: range_of(view_text, "title", occurrence),
        })
        .collect::<Vec<_>>();
    assert_eq!(occurrences, expected);
    for occurrence in 2..4 {
        assert_ne!(
            definition(
                &snapshot,
                &view,
                position_of(view_text, "title", occurrence)
            ),
            Some(lsp_types::Location {
                uri: models.parse().expect("valid uri"),
                range: declaration,
            }),
            "array key {occurrence} has no written element type"
        );
    }

    let rename_view_text = "import { Item, Group } from './models';\n\
                            const direct: Item[] = [{ title: 'direct' }];\n\
                            const nested: Group[] = [{ \"items\": [{ \"title\": 'nested' }] }];\n";
    project.edit("entry/src/main/ets/view.ets", rename_view_text);
    let snapshot = project.snapshot();
    let edit = rename(
        &snapshot,
        &view,
        position_of(rename_view_text, "title", 1),
        "headline",
    )
    .expect("typed array key can be renamed")
    .expect("typed array key produces an edit");
    let updated = apply(edit, &[(&models, models_text), (&view, rename_view_text)]);
    assert!(updated[&models].contains("headline: string"));
    assert!(updated[&view].contains("headline: 'direct'"));
    assert!(updated[&view].contains("\"headline\": 'nested'"));
}

#[test]
fn default_imported_array_elements_join_the_consumed_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let item_text =
        "export default class Item {\n  id: number = 0;\n  thumbnail: string = '';\n}\n";
    let viewmodel_text = "import Item from './Item';\n\
                          class ViewModel {\n\
                            getList(): Item[] { return defaultList; }\n\
                          }\n\
                          const instance = new ViewModel();\n\
                          export default instance as ViewModel;\n\
                          const defaultList: Item[] = [\n\
                            { id: 0, thumbnail: 'first' },\n\
                            { id: 1, thumbnail: 'second' }\n\
                          ]\n";
    let component_text = "import Item from './Item';\n\
                          import ViewModel from './ViewModel';\n\
                          export function render(item: Item): string { return item.thumbnail; }\n\
                          export const items = ViewModel.getList();\n";
    let item = project.open("entry/src/main/ets/Item.ets", item_text);
    let viewmodel = project.open("entry/src/main/ets/ViewModel.ets", viewmodel_text);
    let component = project.open("entry/src/main/ets/Component.ets", component_text);
    let snapshot = project.snapshot();
    assert_eq!(
        definition(
            &snapshot,
            &viewmodel,
            position_of(viewmodel_text, "thumbnail", 0)
        ),
        Some(lsp_types::Location {
            uri: item.parse().expect("valid uri"),
            range: range_of(item_text, "thumbnail", 0),
        }),
    );
    let occurrences = references(
        &snapshot,
        &item,
        position_of(item_text, "thumbnail", 0),
        false,
    );
    let declaration = lsp_types::Location {
        uri: viewmodel.parse().expect("valid uri"),
        range: range_of(viewmodel_text, "thumbnail", 0),
    };
    assert!(
        occurrences.contains(&declaration),
        "viewmodel array key: {occurrences:?}"
    );
    assert!(
        occurrences.contains(&lsp_types::Location {
            uri: viewmodel.parse().expect("valid uri"),
            range: range_of(viewmodel_text, "thumbnail", 1),
        }),
        "second viewmodel array key: {occurrences:?}"
    );
    assert!(
        occurrences.contains(&lsp_types::Location {
            uri: component.parse().expect("valid uri"),
            range: range_of(component_text, "thumbnail", 0),
        }),
        "consumer read: {occurrences:?}"
    );
}

#[test]
fn typed_annotation_key_and_read_rename_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let models = project.open("entry/src/main/ets/models.ets", MODELS);
    let view = project.open("entry/src/main/ets/view.ets", VIEW);
    let snapshot = project.snapshot();

    let at = position_of(MODELS, "payment", 0);
    // The key is a spelling of the member: definition from the key lands on the
    // member's declaration, and the member's references carry the key.
    let position = position_of(VIEW, "payment", 0);
    assert_eq!(
        definition(&snapshot, &view, position),
        Some(lsp_types::Location {
            uri: models.parse().expect("valid uri"),
            range: arkts_lsp_test_support::coords::range_of(MODELS, "payment", 0),
        }),
        "a contextual key names the member its literal's type declares"
    );

    let member_references = references(&snapshot, &models, at, true);
    assert_eq!(
        member_references.len(),
        3,
        "declaration, contextual key and read are one member: {member_references:?}"
    );
    // The key is an entry point of its own: references from the key answer the
    // same member set, and rename from it edits the same documents.
    assert_eq!(
        references(&snapshot, &view, position, false).len(),
        2,
        "the key and the read are the same member from the key's own caret"
    );
    let from_key = rename(&snapshot, &view, position, "amount")
        .expect("the key's request is answerable")
        .expect("the key renames through its member");
    let mut touched: Vec<String> = from_key
        .changes
        .as_ref()
        .expect("workspace edit")
        .keys()
        .map(|uri| uri.as_str().to_string())
        .collect();
    touched.sort();
    let mut expected = vec![models.clone(), view.clone()];
    expected.sort();
    assert_eq!(
        touched, expected,
        "the key's rename reaches the declaration"
    );

    let edit = rename(&snapshot, &models, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    let applied = apply(edit, &[(&models, MODELS), (&view, VIEW)]);
    assert_eq!(
        applied.get(&models).unwrap(),
        "export class Count {\n  amount: number = 0;\n  sale: number = 0;\n}\n"
    );
    assert_eq!(
        applied.get(&view).unwrap(),
        "import { Count } from './models';\nconst value: Count = { amount: 0, sale: 0 };\nconst total = value.amount;\n",
        "the contextual key and the read move with the declaration; no old key is left"
    );
}

// ---------------------------------------------------------------------------
// Success: a provable field re-assignment (`this.value = { … }`)
// ---------------------------------------------------------------------------

const FIELD_ASSIGNMENT: &str = r#"class Count {
  payment: number = 0;
  sale: number = 0;
}
class Holder {
  value: Count = { payment: 0 };
  reset() {
    this.value = { payment: 1, sale: 0 };
  }
}
"#;

#[test]
fn field_reassignment_key_renames_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", FIELD_ASSIGNMENT);
    let snapshot = project.snapshot();
    let at = position_of(FIELD_ASSIGNMENT, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    let applied = apply(edit, &[(&index, FIELD_ASSIGNMENT)]);
    assert_eq!(
        applied.get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
  sale: number = 0;
}
class Holder {
  value: Count = { amount: 0 };
  reset() {
    this.value = { amount: 1, sale: 0 };
  }
}
"#,
        "both the annotated field initializer and the provable re-assignment key follow the member"
    );
}

// ---------------------------------------------------------------------------
// Success: alias and re-export contexts
// ---------------------------------------------------------------------------

const ALIAS_TYPES: &str = "import { Count } from './models';\nexport type Alias = Count;\n";
const ALIAS_VIEW: &str = "import { Alias } from './types';\nconst value: Alias = { payment: 0 };\n";

#[test]
fn alias_and_re_export_context_key_renames_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let models = project.open("entry/src/main/ets/models.ets", MODELS);
    project.open("entry/src/main/ets/types.ets", ALIAS_TYPES);
    let view = project.open("entry/src/main/ets/view.ets", ALIAS_VIEW);
    let snapshot = project.snapshot();
    let at = position_of(MODELS, "payment", 0);
    let edit = rename(&snapshot, &models, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    let applied = apply(edit, &[(&models, MODELS), (&view, ALIAS_VIEW)]);
    assert_eq!(
        applied.get(&view).unwrap(),
        "import { Alias } from './types';\nconst value: Alias = { amount: 0 };\n",
        "an imported alias of the class is the same written context"
    );
}

// ---------------------------------------------------------------------------
// Boundary: another body, no context and a neutral context stay out
// ---------------------------------------------------------------------------

const OTHER_CONTEXT: &str = r#"class Count {
  payment: number = 0;
}
class Other {
  payment: number = 0;
}
const value: Count = { payment: 0 };
const other: Other = { payment: 0 };
const plain = { payment: 0 };
const wide: unknown = { payment: 0 };
"#;

#[test]
fn other_or_untyped_contexts_are_not_edited() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", OTHER_CONTEXT);
    let snapshot = project.snapshot();
    let at = position_of(OTHER_CONTEXT, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    let applied = apply(edit, &[(&index, OTHER_CONTEXT)]);
    assert_eq!(
        applied.get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
}
class Other {
  payment: number = 0;
}
const value: Count = { amount: 0 };
const other: Other = { payment: 0 };
const plain = { payment: 0 };
const wide: unknown = { payment: 0 };
"#,
        "only the Count-typed literal's key follows the member"
    );
}

// ---------------------------------------------------------------------------
// Boundary: shorthand keeps the local it spells
// ---------------------------------------------------------------------------

const SHORTHAND_VIEW: &str = r#"class Count {
  payment: number = 0;
}
function read(payment: number) {
  const value: Count = { payment };
  return value.payment + payment;
}
"#;

#[test]
fn shorthand_key_keeps_its_local() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", SHORTHAND_VIEW);
    let snapshot = project.snapshot();
    let at = position_of(SHORTHAND_VIEW, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    let applied = apply(edit, &[(&index, SHORTHAND_VIEW)]);
    assert_eq!(
        applied.get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
}
function read(payment: number) {
  const value: Count = { amount: payment };
  return value.amount + payment;
}
"#,
        "the member keeps the local its shorthand spells"
    );
}

// ---------------------------------------------------------------------------
// Boundary: inheritance through a readable chain, and an unreadable one
// ---------------------------------------------------------------------------

const INHERITED: &str = r#"class Base {
  payment: number = 0;
}
class Sub extends Base {
  sale: number = 0;
}
const value: Sub = { payment: 0, sale: 0 };
"#;

#[test]
fn inherited_member_key_renames_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", INHERITED);
    let snapshot = project.snapshot();
    let at = position_of(INHERITED, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the inherited member renames");
    let applied = apply(edit, &[(&index, INHERITED)]);
    assert_eq!(
        applied.get(&index).unwrap(),
        r#"class Base {
  amount: number = 0;
}
class Sub extends Base {
  sale: number = 0;
}
const value: Sub = { amount: 0, sale: 0 };
"#,
        "a subclass-typed literal's key spells the inherited member"
    );
}

const UNREADABLE_HERITAGE: &str = r#"class Base {
  payment: number = 0;
}
function mixin(base: any) {
  return base;
}
class Sub extends mixin(Base) {}
const value: Sub = { payment: 0 };
"#;

#[test]
fn unreadable_heritage_context_refuses() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", UNREADABLE_HERITAGE);
    let snapshot = project.snapshot();
    let at = position_of(UNREADABLE_HERITAGE, "payment", 0);
    let answer = rename(&snapshot, &index, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "an unreadable heritage chain may reach the member, so the key refuses: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Failure: a union context may be the member, so the rename refuses
// ---------------------------------------------------------------------------

const UNION_CONTEXT: &str = r#"class Count {
  payment: number = 0;
}
class Other {
  payment: number = 0;
}
const value: Count | Other = { payment: 0 };
"#;

#[test]
fn union_context_refuses_instead_of_a_partial_edit() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", UNION_CONTEXT);
    let snapshot = project.snapshot();
    let at = position_of(UNION_CONTEXT, "payment", 0);
    let answer = rename(&snapshot, &index, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "a key that may be the member must refuse, not answer a partial edit: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Failure: a cyclic alias context refuses (no recursion, no partial edit)
// ---------------------------------------------------------------------------

const CYCLE_TYPES: &str = "import { Count } from './models';\nexport type A = A;\n";
const CYCLE_VIEW: &str = "import { A } from './types';\nconst value: A = { payment: 0 };\n";

#[test]
fn cyclic_alias_context_refuses_without_recursing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let models = project.open("entry/src/main/ets/models.ets", MODELS);
    project.open("entry/src/main/ets/types.ets", CYCLE_TYPES);
    project.open("entry/src/main/ets/view.ets", CYCLE_VIEW);
    let snapshot = project.snapshot();
    let at = position_of(MODELS, "payment", 0);
    let answer = rename(&snapshot, &models, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "an alias cycle is no proof, so the rename must refuse: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Identity: a subclass override owns the key, the base member does not
// ---------------------------------------------------------------------------

const OVERRIDE: &str = r#"class Base {
  payment: number = 0;
}
class Sub extends Base {
  payment: number = 1;
}
const value: Sub = { payment: 0 };
const total = value.payment;
"#;

/// The location of the `occurrence`-th `payment` in `source`, an exact member
/// declaration the answer must agree on.
fn payment_at(uri: &str, source: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, "payment", occurrence),
    }
}

#[test]
fn subclass_override_key_follows_the_nearest_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", OVERRIDE);
    let snapshot = project.snapshot();
    // Occurrences: 0 Base declaration, 1 Sub declaration, 2 literal key, 3 read.
    let base = position_of(OVERRIDE, "payment", 0);
    let key = position_of(OVERRIDE, "payment", 2);
    let sub = position_of(OVERRIDE, "payment", 1);

    // The key belongs to Sub: definition from it lands on the override, and the
    // override's references carry the key and the read.
    assert_eq!(
        definition(&snapshot, &index, key),
        Some(payment_at(&index, OVERRIDE, 1)),
        "a Sub-typed literal's key names Sub.payment, not the shadowed Base.payment"
    );
    assert_eq!(
        references(&snapshot, &index, key, true).len(),
        3,
        "Sub.payment = declaration + key + read"
    );
    assert_eq!(
        references(&snapshot, &index, sub, true).len(),
        3,
        "the override's own set is the same three tokens"
    );

    // Base's set is its declaration alone: the key and the read are Sub's.
    let from_base = rename(&snapshot, &index, base, "amount")
        .expect("the base member is answerable")
        .expect("the base member renames");
    let applied = apply(from_base, &[(&index, OVERRIDE)]);
    assert_eq!(
        applied.get(&index).unwrap(),
        r#"class Base {
  amount: number = 0;
}
class Sub extends Base {
  payment: number = 1;
}
const value: Sub = { payment: 0 };
const total = value.payment;
"#,
        "renaming the shadowed base member must not rewrite a Sub-typed literal key"
    );

    // The override's rename rewrites its declaration, the key and the read.
    let from_sub = rename(&snapshot, &index, sub, "amount")
        .expect("the override is answerable")
        .expect("the override renames");
    let applied = apply(from_sub, &[(&index, OVERRIDE)]);
    assert_eq!(
        applied.get(&index).unwrap(),
        r#"class Base {
  payment: number = 0;
}
class Sub extends Base {
  amount: number = 1;
}
const value: Sub = { amount: 0 };
const total = value.amount;
"#,
        "the override's rename keeps one member identity across key and read"
    );
    // From the key itself the same member set is edited.
    let from_key = rename(&snapshot, &index, key, "amount")
        .expect("the key is answerable")
        .expect("the key renames through the override");
    assert_eq!(
        apply(from_key, &[(&index, OVERRIDE)]).get(&index).unwrap(),
        "class Base {\n  payment: number = 0;\n}\nclass Sub extends Base {\n  amount: number = 1;\n}\nconst value: Sub = { amount: 0 };\nconst total = value.amount;\n"
    );
}

const THREE_LEVEL_OVERRIDE: &str = r#"class Root {
  payment: number = 0;
}
class Mid extends Root {
  payment: number = 1;
}
class Leaf extends Mid {}
const value: Leaf = { payment: 0 };
const total = value.payment;
"#;

#[test]
fn three_level_override_key_follows_the_nearest_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", THREE_LEVEL_OVERRIDE);
    let snapshot = project.snapshot();
    // Occurrences: 0 Root, 1 Mid, 2 key, 3 read.
    let root = position_of(THREE_LEVEL_OVERRIDE, "payment", 0);
    let mid = position_of(THREE_LEVEL_OVERRIDE, "payment", 1);
    let key = position_of(THREE_LEVEL_OVERRIDE, "payment", 2);

    assert_eq!(
        definition(&snapshot, &index, key),
        Some(payment_at(&index, THREE_LEVEL_OVERRIDE, 1)),
        "the nearer Mid declaration owns a Leaf-typed literal's key"
    );
    let from_root = rename(&snapshot, &index, root, "amount")
        .expect("the root member is answerable")
        .expect("the root member renames");
    assert_eq!(
        apply(from_root, &[(&index, THREE_LEVEL_OVERRIDE)])
            .get(&index)
            .unwrap(),
        r#"class Root {
  amount: number = 0;
}
class Mid extends Root {
  payment: number = 1;
}
class Leaf extends Mid {}
const value: Leaf = { payment: 0 };
const total = value.payment;
"#,
        "the shadowed root member must not claim a nearer declaration's key"
    );
    let mid_references = references(&snapshot, &index, mid, true);
    assert!(
        mid_references
            .iter()
            .any(|reference| reference.range == range_of(THREE_LEVEL_OVERRIDE, "payment", 2)),
        "Mid.payment's set carries the Leaf-typed literal's key: {mid_references:?}"
    );
}

const THREE_LEVEL_INHERIT: &str = r#"class Root {
  payment: number = 0;
}
class Mid extends Root {}
class Leaf extends Mid {}
const value: Leaf = { payment: 0 };
"#;

#[test]
fn three_level_inheritance_still_reaches_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", THREE_LEVEL_INHERIT);
    let snapshot = project.snapshot();
    let root = position_of(THREE_LEVEL_INHERIT, "payment", 0);
    let edit = rename(&snapshot, &index, root, "amount")
        .expect("the shape is answerable")
        .expect("the inherited member renames");
    assert_eq!(
        apply(edit, &[(&index, THREE_LEVEL_INHERIT)])
            .get(&index)
            .unwrap(),
        r#"class Root {
  amount: number = 0;
}
class Mid extends Root {}
class Leaf extends Mid {}
const value: Leaf = { amount: 0 };
"#,
        "a chain with no nearer declaration keeps the root member's key"
    );
}

// ---------------------------------------------------------------------------
// Wrappers: parentheses around the literal pass the annotation through
// ---------------------------------------------------------------------------

const PARENTHESIZED: &str = r#"class Count {
  payment: number = 0;
  sale: number = 0;
}
const value: Count = (({ payment: 0, sale: 1 }));
const total = value.payment;
"#;

#[test]
fn parenthesized_annotation_key_renames_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", PARENTHESIZED);
    let snapshot = project.snapshot();
    let at = position_of(PARENTHESIZED, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, PARENTHESIZED)]).get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
  sale: number = 0;
}
const value: Count = (({ amount: 0, sale: 1 }));
const total = value.amount;
"#,
        "parentheses around the initializer do not hide the written context"
    );
}

// ---------------------------------------------------------------------------
// Failure: a pattern annotation may name the member, so it refuses
// ---------------------------------------------------------------------------

const DESTRUCTURED: &str = r#"class Count {
  a: number = 0;
  payment: number = 0;
}
const { a }: Count = { payment: 0 };
const total = { a }.a;
"#;

#[test]
fn destructuring_annotation_refuses_instead_of_a_partial_edit() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", DESTRUCTURED);
    let snapshot = project.snapshot();
    let at = position_of(DESTRUCTURED, "payment", 0);
    let answer = rename(&snapshot, &index, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "a destructuring declaration's annotation types its value, so the key may be the member: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Narrowing: generic and anonymous contexts no longer over-refuse
// ---------------------------------------------------------------------------

const GENERIC_ANON: &str = r#"class Count {
  payment: number = 0;
}
class Options<T> {
  payment: number = 0;
}
const opts: Options<string> = { payment: 0 };
const anon: { payment: number } = { payment: 0 };
const value: Count = { payment: 0 };
"#;

#[test]
fn generic_and_anonymous_contexts_do_not_refuse_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", GENERIC_ANON);
    let snapshot = project.snapshot();
    // Occurrences: 0 Count, 1 Options, 2 opts key, 3 anon key, 4 Count key.
    let at = position_of(GENERIC_ANON, "payment", 0);
    assert_eq!(
        definition(&snapshot, &index, position_of(GENERIC_ANON, "payment", 2)),
        Some(payment_at(&index, GENERIC_ANON, 1)),
        "an `Options<string>` key still anchors Options.payment"
    );
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("an unrelated generic/anonymous literal must not refuse the rename")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, GENERIC_ANON)]).get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
}
class Options<T> {
  payment: number = 0;
}
const opts: Options<string> = { payment: 0 };
const anon: { payment: number } = { payment: 0 };
const value: Count = { amount: 0 };
"#,
        "generic type arguments are a different body, and an inline object type is anonymous"
    );
}

// ---------------------------------------------------------------------------
// The issue's real ArkUI shape: a decorated state field and a spread literal
// ---------------------------------------------------------------------------

const STATE_FIELD: &str = r#"class Count {
  payment: number = 0;
  sale: number = 0;
}
class Page {
  @State orderCount: Count = { payment: 0, sale: 0 };
  queryOrderList() {
    this.orderCount = { payment: 1, sale: 0 };
  }
}
"#;

#[test]
fn decorated_state_field_key_renames_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", STATE_FIELD);
    let snapshot = project.snapshot();
    let at = position_of(STATE_FIELD, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, STATE_FIELD)]).get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
  sale: number = 0;
}
class Page {
  @State orderCount: Count = { amount: 0, sale: 0 };
  queryOrderList() {
    this.orderCount = { amount: 1, sale: 0 };
  }
}
"#,
        "the real ArkUI shape's decorated field and field re-assignment follow the member"
    );
}

const SPREAD: &str = r#"class Count {
  payment: number = 0;
  sale: number = 0;
}
const base: Count = { payment: 0, sale: 0 };
const value: Count = { ...base, payment: 1 };
"#;

#[test]
fn spread_literal_key_still_renames_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", SPREAD);
    let snapshot = project.snapshot();
    let at = position_of(SPREAD, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, SPREAD)]).get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
  sale: number = 0;
}
const base: Count = { amount: 0, sale: 0 };
const value: Count = { ...base, amount: 1 };
"#,
        "a spread sibling does not hide the explicit key that follows it"
    );
}

// ---------------------------------------------------------------------------
// Failure: a real cross-file alias cycle refuses without recursing
// ---------------------------------------------------------------------------

const CYCLE_A: &str = "import { B } from './b';\nexport type A = B;\n";
const CYCLE_B: &str = "import { A } from './a';\nexport type B = A;\n";
const CROSS_CYCLE_VIEW: &str = "import { A } from './a';\nconst value: A = { payment: 0 };\n";

#[test]
fn cross_file_alias_cycle_context_refuses() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let models = project.open("entry/src/main/ets/models.ets", MODELS);
    project.open("entry/src/main/ets/a.ets", CYCLE_A);
    project.open("entry/src/main/ets/b.ets", CYCLE_B);
    project.open("entry/src/main/ets/view.ets", CROSS_CYCLE_VIEW);
    let snapshot = project.snapshot();
    let at = position_of(MODELS, "payment", 0);
    let answer = rename(&snapshot, &models, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "a cross-file alias cycle is no proof, so the key refuses: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// The annotation types only the initializer value, not a subexpression
// ---------------------------------------------------------------------------

const MEMBER_ACCESS_AFTER_LITERAL: &str = r#"class Count {
  payment: number = 0;
}
const value: Count = { payment: new Count() }.payment;
"#;

#[test]
fn member_access_after_literal_is_not_a_context() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", MEMBER_ACCESS_AFTER_LITERAL);
    let snapshot = project.snapshot();
    let at = position_of(MEMBER_ACCESS_AFTER_LITERAL, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the member is answerable")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, MEMBER_ACCESS_AFTER_LITERAL)])
            .get(&index)
            .unwrap(),
        r#"class Count {
  amount: number = 0;
}
const value: Count = { payment: new Count() }.payment;
"#,
        "`= {{ … }}.member` is a subexpression; its key belongs to no Count annotation"
    );
}

const ASSERTED_LITERAL: &str = r#"class Count {
  payment: number = 0;
}
class Other {
  payment: number = 0;
}
const asValue: Count = { payment: 0 } as Other;
const satisfiesValue: Count = { payment: 0 } satisfies Other;
"#;

#[test]
fn asserted_literal_is_not_a_count_context() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", ASSERTED_LITERAL);
    let snapshot = project.snapshot();
    let at = position_of(ASSERTED_LITERAL, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the member is answerable")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, ASSERTED_LITERAL)])
            .get(&index)
            .unwrap(),
        r#"class Count {
  amount: number = 0;
}
class Other {
  payment: number = 0;
}
const asValue: Count = { payment: 0 } as Other;
const satisfiesValue: Count = { payment: 0 } satisfies Other;
"#,
        "`as`/`satisfies` re-type the literal as Other; Count's annotation does not reach its key"
    );
}

// ---------------------------------------------------------------------------
// String keys: a quoted or statically-computed key spells the same member
// ---------------------------------------------------------------------------

const STRING_KEYS: &str = r#"class Count {
  payment: number = 0;
}
const quoted: Count = { 'payment': 0 };
const computed: Count = { ['payment']: 0 };
const total = quoted.payment + computed.payment;
"#;

#[test]
fn quoted_and_computed_string_keys_rename_with_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", STRING_KEYS);
    let snapshot = project.snapshot();
    let at = position_of(STRING_KEYS, "payment", 0);
    let edit = rename(&snapshot, &index, at, "amount")
        .expect("the shape is answerable")
        .expect("the member renames");
    assert_eq!(
        apply(edit, &[(&index, STRING_KEYS)]).get(&index).unwrap(),
        r#"class Count {
  amount: number = 0;
}
const quoted: Count = { 'amount': 0 };
const computed: Count = { ['amount']: 0 };
const total = quoted.amount + computed.amount;
"#,
        "the string content is the edit range, so the quotes survive"
    );
}

const STRING_KEY_UNION: &str = r#"class Count {
  payment: number = 0;
}
class Other {
  payment: number = 0;
}
const value: Count | Other = { 'payment': 0 };
"#;

#[test]
fn ambiguous_context_string_key_refuses() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", STRING_KEY_UNION);
    let snapshot = project.snapshot();
    let at = position_of(STRING_KEY_UNION, "payment", 0);
    let answer = rename(&snapshot, &index, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "a string key in a union context may be the member, so the edit refuses: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Freshness: removing the export makes the annotation unresolved and refuses
// ---------------------------------------------------------------------------

#[test]
fn removing_the_export_refuses_instead_of_leaving_a_stale_key() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let models = project.open("entry/src/main/ets/models.ets", MODELS);
    project.open("entry/src/main/ets/view.ets", VIEW);
    let snapshot = project.snapshot();
    let at = position_of(MODELS, "payment", 0);
    // Still exported: the key is in the member's set.
    assert_eq!(references(&snapshot, &models, at, true).len(), 3);

    let unexported = MODELS.replace("export ", "");
    project.edit("entry/src/main/ets/models.ets", &unexported);
    let snapshot = project.snapshot();
    let answer = rename(&snapshot, &models, at, "amount");
    assert!(
        matches!(answer, Err(RenameError::IncompleteProject(_))),
        "an unresolved importer annotation may still name the member; refuse rather than leave the key: {answer:?}"
    );
}

// ---------------------------------------------------------------------------
// Cleanup: removing the annotation takes the key back out of the set
// ---------------------------------------------------------------------------

#[test]
fn removing_the_annotation_drops_the_key_from_the_set() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/Index.ets", OTHER_CONTEXT);
    let snapshot = project.snapshot();
    let at = position_of(OTHER_CONTEXT, "payment", 0);
    let before = references(&snapshot, &index, at, true);
    assert_eq!(before.len(), 2, "declaration and the Count-typed key");

    let edited = OTHER_CONTEXT.replace(
        "const value: Count = { payment: 0 };",
        "const value = { payment: 0 };",
    );
    project.edit("entry/src/main/ets/Index.ets", &edited);
    let snapshot = project.snapshot();
    let after = references(&snapshot, &index, at, true);
    assert_eq!(
        after.len(),
        1,
        "without the written context the key is the literal's own property again"
    );
}
