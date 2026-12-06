//! Cross-file hover (`textDocument/hover` over the module graph), task
//! package S2 item 5 and the hover half of S4.
//!
//! Hover used to be an in-file, name-keyed lookup: the identifier under the
//! caret resolved against the first same-named symbol of the anchor document,
//! so a use of an imported binding described the *import statement*. These
//! tests pin the contract that replaced it: an identifier the in-file scope
//! does not declare (an **import binding**, or an **ambient** name with no
//! in-file declaration at all) resolves through the navigation core
//! definition and references consume, and hover describes the resolved
//! declaration at its own location — in another file when that is where the
//! declaration lives.
//!
//! The content contract, pinned literally by the assertions below:
//!
//! * the headline is the resolved declaration's decorators, kind detail and
//!   name, read from the declaring file;
//! * the location line is `declared at line <L>, character <C> in <file
//!   name>`: the in-file line with the declaring file's **name** (never a
//!   path) appended;
//! * the inferred `type:` line, when body inference has one under the caret,
//!   is still read in the anchor document;
//! * the hover `range` covers the identifier under the cursor in the anchor
//!   document.
//!
//! Coverage:
//! * success — a use of an import binding whose declaration is in a **closed**
//!   sibling project file, and a `@kit.*`-shaped re-export barrel: page →
//!   barrel → implementation, from both the page and the barrel;
//! * boundary — a local declaration shadows a same-named import binding (the
//!   in-file answer stays byte-identical), and the anchor row of the barrel
//!   keeps navigating to the implementation;
//! * failure — an unresolvable import keeps the import-statement hover, and a
//!   position that names no identifier answers `None`;
//! * budget — a preloaded snapshot answers hover with `provider_reads()`
//!   unchanged at zero, twice in a row;
//! * SDK — a declaration in a closed `.d.ts` under a hermetic temporary SDK,
//!   reached through a `@kit.*` barrel (`SdkModel::load` over `MemLoaderIo`),
//!   and an **ambient** SDK component attribute (`Text('x').fontSize(12)`)
//!   whose resolved declaration wins over the synthesized ArkUI attribute
//!   summary;
//! * precedence — with no SDK present (`SdkModel::empty()`) the ArkUI
//!   component summary still answers after an empty navigation answer, so the
//!   ambient trigger changes no hermetic fixture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{position_of, range_of};
use arkts_lsp_test_support::snapshot::single_module_project;

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, written and opened hermetically
/// (the `crossfile_navigation.rs` harness, over the production filesystem
/// provider).
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    /// Build the project model by hand (the unit_resolution convention): no
    /// manifest discovery, so the fixture needs no manifests at all.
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
                oh_modules_roots: spec.oh_modules.iter().map(|rel| root.join(rel)).collect(),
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
            config_digest: "crossfile-hover".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Write `rel` under the project root and open it as a document.
    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.write(rel, text);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` under the project root **without** opening it: a closed
    /// sibling the preload freezes as an input.
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// The current snapshot, over a **preloaded** project: every file under
    /// the module source root is a database input, so the closed sibling
    /// answers from the frozen table rather than from the provider.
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
    oh_modules: Vec<&'static str>,
}

impl ModuleSpec {
    fn module(name: &'static str, dir: &'static str) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
            oh_modules: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------- helpers

/// The markdown value of a hover, asserting the markdown contents kind.
fn hover_value(snapshot: &AnalysisSnapshot, uri: &str, position: lsp_types::Position) -> String {
    let hovered = hover(snapshot, uri, position).expect("hover answers");
    let lsp_types::HoverContents::Markup(markup) = hovered.contents else {
        panic!("hover uses markdown contents");
    };
    assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
    markup.value
}

/// The location of the `occurrence`-th `needle` in `source` under `uri` — the
/// answer `definition` must give, so hover can be compared against it.
fn location(uri: &str, source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

// --------------------------------------------------- relative project import

const INDEX: &str = "entry/src/main/ets/pages/Index.ets";
const HELPERS: &str = "entry/src/main/ets/pages/helpers.ets";

const INDEX_TEXT: &str = "import { helper } from './helpers';\nconst total = helper + 1;\n";
const HELPERS_TEXT: &str = "export const helper = 1;\n";

const DOCUMENTED_INDEX: &str = "entry/src/main/ets/pages/Documented.ets";
const DOCUMENTED_HELPERS: &str = "entry/src/main/ets/pages/documented-helpers.ets";

const DOCUMENTED_INDEX_TEXT: &str =
    "import { documentedValue } from './documented-helpers';\nconst total = documentedValue + 1;\n";
/// The declaring file's declaration leads with its own JSDoc: the cross-file
/// hover must carry it, read from the **declaring** file.
const DOCUMENTED_HELPERS_TEXT: &str = "/**\n\
 * The documented helper.\n\
 *\n\
 * @since 7\n\
 */\n\
export const documentedValue = 1;\n";

#[test]
fn this_hover_describes_the_receiver_expression() {
    let source = "class Box { read() { return this.value; } value = { this: 1 }; }";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    let answer = hover(&snapshot, &uri, position_of(source, "this", 0)).unwrap();
    assert_eq!(answer.range, Some(range_of(source, "this", 0)));
    assert_eq!(
        hover_value(&snapshot, &uri, position_of(source, "this", 0)),
        "```ets\nthis: this\n```"
    );
    assert!(hover(&snapshot, &uri, position_of(source, "this", 1)).is_none());
}

/// **Contract.** Hover on a use site of an import binding whose declaration
/// is in a **closed** sibling project file describes that declaration: the
/// declaring file's own headline, and a location line that appends the
/// declaring file's **name** to the in-file wording. The answer matches the
/// one `definition` gives, and the hover `range` still covers the identifier
/// under the cursor in the open anchor document.
#[test]
fn hover_on_a_closed_project_import_describes_the_declaration() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, INDEX_TEXT);
    let helpers = project.write(HELPERS, HELPERS_TEXT);
    let helpers_uri = path_to_uri(&helpers);
    let snapshot = project.snapshot();

    // The anchor is open; the declaring file is closed and served from the
    // frozen inputs.
    assert!(snapshot.document(&index).is_some(), "the anchor is open");
    assert!(
        snapshot.document(&helpers_uri).is_none(),
        "the declaring file is closed"
    );

    let use_site = position_of(INDEX_TEXT, "helper", 1);
    let expected = location(&helpers_uri, HELPERS_TEXT, "helper", 0);
    assert_eq!(
        definition(&snapshot, &index, use_site),
        Some(expected),
        "definition lands on the closed declaration"
    );
    assert_eq!(
        hover_value(&snapshot, &index, use_site),
        "```ets\nconst helper\n```\n\ndeclared at line 0, character 13 in helpers.ets",
        "hover describes the declaration in the closed file"
    );
    // The hover range is the identifier under the cursor in the anchor.
    let hovered = hover(&snapshot, &index, use_site).expect("hover");
    assert_eq!(
        hovered.range,
        Some(range_of(INDEX_TEXT, "helper", 1)),
        "the range covers the anchor's identifier"
    );
}

/// **.** A member reached through an imported receiver keeps the
/// same owner-qualified property/method shape as a member hovered in its own
/// file. The bare binder headline (`field VALUE`, `function run`) omitted the
/// receiver identity DevEco reports.
#[test]
fn a_cross_file_type_member_keeps_its_owner_qualified_headline() {
    const INDEX: &str = "entry/src/main/ets/pages/MemberHover.ets";
    const COUNTER: &str = "entry/src/main/ets/pages/counter.ets";
    const INDEX_TEXT: &str = "\
import { Counter } from './counter';
const value = Counter.VALUE;
const result = new Counter().run();
";
    const COUNTER_TEXT: &str = "\
export class Counter {
  static readonly VALUE: number = 1;
  run(): number { return 1; }
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, INDEX_TEXT);
    project.write(COUNTER, COUNTER_TEXT);
    let snapshot = project.snapshot();

    let property = hover_value(&snapshot, &index, position_of(INDEX_TEXT, "VALUE", 0));
    assert!(
        property.contains("(property) Counter.VALUE: number"),
        "the imported static member keeps its owner: {property:?}"
    );

    let method = hover_value(&snapshot, &index, position_of(INDEX_TEXT, "run", 0));
    assert!(
        method.contains("(method) Counter.run(): number"),
        "the imported callable keeps its owner: {method:?}"
    );
}

/// **.** An imported enum member reports its enum owner and its
/// declared initializer. The binder's bare `enum member Glad` had neither.
#[test]
fn a_cross_file_enum_member_keeps_its_owner_and_initializer() {
    const INDEX: &str = "entry/src/main/ets/pages/EnumHover.ets";
    const MOOD: &str = "entry/src/main/ets/pages/mood.ets";
    const INDEX_TEXT: &str = "\
import { Mood } from './mood';
const mood = Mood.Glad;
";
    const MOOD_TEXT: &str = "\
export enum Mood {
  Glad = 'happy',
  Sad = 'sad',
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, INDEX_TEXT);
    project.write(MOOD, MOOD_TEXT);
    let snapshot = project.snapshot();

    let value = hover_value(&snapshot, &index, position_of(INDEX_TEXT, "Glad", 0));
    assert!(
        value.contains("(enum member) Mood.Glad = 'happy'"),
        "the enum member keeps its owner and initializer: {value:?}"
    );
}

/// **.** A default import whose implementation exports a value
/// typed by a same-named class stays the import binding. The value-site
/// fallback is for merged ambient declarations, not for ordinary imports.
#[test]
fn a_default_import_keeps_its_binding_headline() {
    const INDEX: &str = "entry/src/main/ets/pages/ImportHover.ets";
    const SERVICE: &str = "entry/src/main/ets/pages/service.ets";
    const INDEX_TEXT: &str = "\
import Service from './service';
const service = Service;
";
    const SERVICE_TEXT: &str = "\
class Service {}
let service = new Service();
export default service as Service;
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, INDEX_TEXT);
    project.write(SERVICE, SERVICE_TEXT);
    let snapshot = project.snapshot();

    let value = hover_value(&snapshot, &index, position_of(INDEX_TEXT, "Service", 1));
    assert!(
        value.starts_with("```ets\nimport Service"),
        "the anchor import binding keeps its headline: {value:?}"
    );
    assert!(
        !value.contains("class Service"),
        "the merged value-site lookup does not replace the import: {value:?}"
    );
}

/// **.** An unannotated local reports the inferred type in the
/// declaration headline rather than a bare `let name`.
#[test]
fn an_unannotated_local_reports_its_inferred_type() {
    let source = "\
class Page {
  aheadIndex: number = 1;
  offset(index: number): number {
    let coefficient = this.aheadIndex - index;
    return coefficient;
  }
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();

    let value = hover_value(&snapshot, &uri, position_of(source, "coefficient", 1));
    assert!(
        value.contains("let coefficient: number"),
        "the local headline carries its inferred type: {value:?}"
    );
}

/// **Contract (Step 2, declaration-bound documentation).** A declaration in
/// another file carries its own leading JSDoc into the cross-file hover — read
/// from the **declaring** file — while the headline keeps the binder's lighter
/// form and the location line keeps its ` in <file>` clause. Before the fix the
/// cross-file path rendered the headline and location only, so the same
/// declaration documented when hovered in its own file was bare when reached
/// across the boundary.
#[test]
fn a_cross_file_declaration_carries_its_bound_documentation() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(DOCUMENTED_INDEX, DOCUMENTED_INDEX_TEXT);
    let helpers = project.write(DOCUMENTED_HELPERS, DOCUMENTED_HELPERS_TEXT);
    let helpers_uri = path_to_uri(&helpers);
    let snapshot = project.snapshot();

    let use_site = position_of(DOCUMENTED_INDEX_TEXT, "documentedValue", 1);
    assert_eq!(
        definition(&snapshot, &index, use_site),
        Some(location(
            &helpers_uri,
            DOCUMENTED_HELPERS_TEXT,
            "documentedValue",
            0
        )),
        "definition lands on the documented declaration"
    );
    let value = hover_value(&snapshot, &index, use_site);
    assert!(
        value.contains("```ets\nconst documentedValue\n```"),
        "the cross-file headline keeps the binder's lighter form: {value:?}"
    );
    assert!(
        value.contains("The documented helper."),
        "the declaring file's own JSDoc is rendered: {value:?}"
    );
    assert!(
        value.contains("@since 7"),
        "the semantic tag survives: {value:?}"
    );
    assert!(
        value.contains("declared at line 5, character 13 in documented-helpers.ets"),
        "the cross-file location line keeps its ` in <file>` clause: {value:?}"
    );
}

/// **Contract.** The import binding token itself resolves to the same
/// declaration, so hover there is cross-file too (the `definition` answer
/// from the binding token is the remote declaration, and hover agrees).
#[test]
fn hover_on_the_import_binding_token_is_cross_file_too() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, INDEX_TEXT);
    let helpers = project.write(HELPERS, HELPERS_TEXT);
    let snapshot = project.snapshot();

    let binding = position_of(INDEX_TEXT, "helper", 0);
    assert_eq!(
        definition(&snapshot, &index, binding),
        Some(location(&path_to_uri(&helpers), HELPERS_TEXT, "helper", 0))
    );
    assert_eq!(
        hover_value(&snapshot, &index, binding),
        "```ets\nconst helper\n```\n\ndeclared at line 0, character 13 in helpers.ets",
        "the binding token describes the remote declaration"
    );
}

// ------------------------------------------------------------------- barrel

const IMPL: &str = "entry/src/main/ets/pages/impl.ets";
const BARREL: &str = "entry/src/main/ets/pages/barrel.ets";
const PAGE: &str = "entry/src/main/ets/pages/page.ets";

const IMPL_TEXT: &str = "export const forwarded = 1;\n";
const BARREL_TEXT: &str = "import { forwarded } from './impl';\nexport { forwarded };\n";
const PAGE_TEXT: &str = "import { forwarded } from './barrel';\nconst total = forwarded + 1;\n";

/// **Contract.** The `@kit.*` barrel shape end to end: `page` imports from
/// `barrel`, which re-exports a binding it imported from `impl`. Hover on
/// `forwarded` in the page (a use site) and in the barrel (the re-export
/// specifier, which reads the barrel's import binding) both describe the
/// declaration in `impl.ets`. Definition at the page use follows the local
/// import binding, whose own definition reaches `impl.ets`.
#[test]
fn barrel_hover_reaches_the_implementation_from_page_and_barrel() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open(PAGE, PAGE_TEXT);
    let barrel = project.open(BARREL, BARREL_TEXT);
    let impl_uri = project.open(IMPL, IMPL_TEXT);
    let snapshot = project.snapshot();

    let expected = location(&impl_uri, IMPL_TEXT, "forwarded", 0);
    let declaration = position_of(IMPL_TEXT, "forwarded", 0);

    // Page: the use site of the re-exported name.
    let page_use = position_of(PAGE_TEXT, "forwarded", 1);
    assert_eq!(
        definition(&snapshot, &page, page_use),
        Some(location(&page, PAGE_TEXT, "forwarded", 0)),
        "definition at the use names the local import binding"
    );
    assert_eq!(
        definition(&snapshot, &page, position_of(PAGE_TEXT, "forwarded", 0)),
        Some(expected.clone()),
        "definition at the import binding reaches the implementation"
    );
    assert_eq!(
        hover_value(&snapshot, &page, page_use),
        "```ets\nconst forwarded\n```\n\ndeclared at line 0, character 13 in impl.ets"
    );

    // Barrel: the use site of the barrel's own import binding inside the
    // re-export clause.
    let barrel_use = position_of(BARREL_TEXT, "forwarded", 1);
    assert_eq!(
        definition(&snapshot, &barrel, barrel_use),
        Some(expected.clone()),
        "the barrel's re-export reads the implementation"
    );
    assert_eq!(
        hover_value(&snapshot, &barrel, barrel_use),
        "```ets\nconst forwarded\n```\n\ndeclared at line 0, character 13 in impl.ets"
    );

    // Barrel: the binding token of the import clause resolves the same way.
    assert_eq!(
        hover_value(&snapshot, &barrel, position_of(BARREL_TEXT, "forwarded", 0)),
        "```ets\nconst forwarded\n```\n\ndeclared at line 0, character 13 in impl.ets"
    );

    // And the declaration itself still renders the in-file wording.
    assert_eq!(
        hover_value(&snapshot, &impl_uri, declaration),
        "```ets\nconst forwarded: 1\n```\n\ndeclared at line 0, character 13"
    );
}

// --------------------------------------------------------- shadowing local

const OTHER: &str = "entry/src/main/ets/pages/other.ets";
const SHADOW: &str = "entry/src/main/ets/pages/shadow.ets";

const OTHER_TEXT: &str = "export const x = 1;\n";
const SHADOW_TEXT: &str = "import { x } from './other';\nconst x = 2;\nconst total = x + 1;\n";

/// **Contract.** A local declaration wins over a same-named import binding,
/// exactly as the navigation core resolves the shadow: hover on the use site
/// (and on the declaration) describes the **local** `const x` and keeps the
/// in-file wording — no ` in <file>` clause, no cross-file target. The local
/// declaration's hover is byte-identical to the pre-cross-file output.
#[test]
fn a_local_declaration_shadows_the_import_binding() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let shadow = project.open(SHADOW, SHADOW_TEXT);
    project.write(OTHER, OTHER_TEXT);
    let snapshot = project.snapshot();

    let shadow_declaration = location(&shadow, SHADOW_TEXT, "x", 1);
    assert_eq!(
        definition(&snapshot, &shadow, position_of(SHADOW_TEXT, "x", 2)),
        Some(shadow_declaration),
        "navigation resolves the use to the shadowing local"
    );

    let local = "```ets\nconst x: 2\n```\n\ndeclared at line 1, character 6";
    assert_eq!(
        hover_value(&snapshot, &shadow, position_of(SHADOW_TEXT, "x", 1)),
        local,
        "the shadowing declaration keeps the in-file hover"
    );
    assert_eq!(
        hover_value(&snapshot, &shadow, position_of(SHADOW_TEXT, "x", 2)),
        local,
        "and so does its use site"
    );
}

#[test]
fn a_function_local_and_parameter_resolve_at_their_use_sites() {
    let source = "\
function calculate(parameter: number) {
  let local = parameter + 1;
  local = local + 1;
  let typed: number[] = [local];
  return typed;
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open(INDEX, source);
    let snapshot = project.snapshot();

    assert_eq!(
        hover_value(&snapshot, &page, position_of(source, "local", 2)),
        "```ets\nlet local: number\n```\n\ndeclared at line 1, character 6"
    );
    assert_eq!(
        hover_value(&snapshot, &page, position_of(source, "parameter", 1)),
        "```ets\n(parameter) parameter: number\n```\n\ndeclared at line 0, character 19"
    );
    let typed = hover_value(&snapshot, &page, position_of(source, "typed", 1));
    assert!(
        typed.contains("```ets\nlet typed: number[]\n```"),
        "the local Hover keeps the written array annotation: {typed}"
    );
}

#[test]
fn lexical_precedence_matches_definition_without_a_module_symbol_walk() {
    let source = "\
function varCase() {
  var g = 1;
  function g() {}
  return g;
}
function letCase() {
  let q = 1;
  function q() {}
  return q;
}
function constCase() {
  const m = 1;
  function m() {}
  return m;
}
function parameterCase(x: number) {
  function x() {}
  return x;
}
function blockCase() {
  function inner() {}
  {
    let inner = 1;
    console.log(inner);
  }
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open(INDEX, source);
    let snapshot = project.snapshot();

    for (name, use_occurrence, declaration_occurrence, headline) in [
        ("g", 2, 1, "function g"),
        ("q", 2, 1, "function q"),
        ("m", 2, 1, "function m"),
        ("x", 2, 0, "(parameter) x: number"),
        ("inner", 2, 1, "let inner: number"),
    ] {
        let use_position = position_of(source, name, use_occurrence);
        let answer = hover(&snapshot, &page, use_position).expect("hover answers");
        assert_eq!(
            answer.range,
            Some(range_of(source, name, use_occurrence)),
            "the hover range stays on the use token"
        );
        assert_eq!(
            definition(&snapshot, &page, use_position)
                .expect("definition answers")
                .range,
            range_of(source, name, declaration_occurrence),
            "the shared precedence names {declaration_occurrence} for {name}"
        );
        let value = hover_value(&snapshot, &page, use_position);
        assert!(
            value.contains(&format!("```ets\n{headline}\n```")),
            "hover uses definition's declaration for {name}: {value}"
        );
    }
}

#[test]
fn declaration_tokens_bind_themselves_before_use_precedence() {
    let source = "\
function varCase() {
  var g = 1;
  function g() {}
}
function letCase() {
  let q = 1;
  function q() {}
}
function constCase() {
  const m = 1;
  function m() {}
}
function parameterCase(x: number) {
  function x() {}
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open(INDEX, source);
    let snapshot = project.snapshot();

    for (name, occurrence, headline) in [
        ("g", 0, "var g: number"),
        ("g", 1, "function g"),
        ("q", 0, "let q: number"),
        ("q", 1, "function q"),
        ("m", 0, "const m: 1"),
        ("m", 1, "function m"),
        ("x", 0, "(parameter) x: number"),
        ("x", 1, "function x"),
    ] {
        let position = position_of(source, name, occurrence);
        assert_eq!(
            definition(&snapshot, &page, position)
                .expect("definition answers the declaration token")
                .range,
            range_of(source, name, occurrence),
            "definition binds the declaration token at occurrence {occurrence} for {name}"
        );
        let value = hover_value(&snapshot, &page, position);
        assert!(
            value.contains(&format!("```ets\n{headline}\n```")),
            "hover binds the declaration token at occurrence {occurrence} for {name}: {value}"
        );
    }
}

#[test]
fn a_wrapped_receiver_does_not_fall_back_to_a_same_named_module_binding() {
    let source = "\
const run = 1;
async function make() {
  return 'value';
}
const result = make().run;
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open(INDEX, source);
    let snapshot = project.snapshot();

    assert!(
        hover(&snapshot, &page, position_of(source, "run", 1)).is_none(),
        "a Promise-like receiver's member fails closed instead of resolving the module const"
    );
}

#[test]
fn a_nested_generic_parameter_stops_at_the_declarator_boundary() {
    let source = "\
function nested(required: Array<Map<string, number[]>>, optional?: number) {
  return required;
}
";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open(INDEX, source);
    let snapshot = project.snapshot();

    let value = hover_value(&snapshot, &page, position_of(source, "required", 1));
    assert!(
        value.contains("```ets\n(parameter) required: Array<Map<string, number[]>>\n```"),
        "the nested generic closes before the next parameter: {value}"
    );
    assert!(
        !value.contains("optional?: number"),
        "the next parameter stays outside the first parameter's Hover: {value}"
    );
}

/// Hover on a closed sibling's imported const keeps the function type's return
/// after the arrow and stops at the real declaration initializer.
fn cross_file_function_type_hover(declaration: &str, name: &str) -> String {
    let page = format!("import {{ {name} }} from './helpers';\nconst probe = {name};\n");
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, &page);
    project.write(HELPERS, declaration);
    let snapshot = project.snapshot();
    hover_value(&snapshot, &index, position_of(&page, name, 1))
}

/// **Contract.** A cross-file const function type is not truncated at `=>`, and
/// the declaration's real `=` does not leak its initializer into the headline.
#[test]
fn a_cross_file_const_function_type_keeps_its_return_after_the_arrow() {
    let value = cross_file_function_type_hover(
        "export const constCallback: (value: number) => string = (value) => String(value);\n",
        "constCallback",
    );
    assert!(
        value.contains("```ets\nconst constCallback: (value: number) => string\n```"),
        "the const declaration keeps the complete function type: {value:?}"
    );
    assert!(
        !value.contains("String(value)"),
        "the initializer remains outside the declaration headline: {value:?}"
    );
}

/// **Contract.** The same arrow and initializer boundaries hold for `let`.
#[test]
fn a_cross_file_let_function_type_keeps_its_return_after_the_arrow() {
    let value = cross_file_function_type_hover(
        "export let letCallback: (value: number) => string = (value) => String(value);\n",
        "letCallback",
    );
    assert!(
        value.contains("```ets\nlet letCallback: (value: number) => string\n```"),
        "the let declaration keeps the complete function type: {value:?}"
    );
    assert!(
        !value.contains("String(value)"),
        "the initializer remains outside the declaration headline: {value:?}"
    );
}

/// **Contract.** A union return type includes every constituent after the
/// arrow instead of falling back to only the parameter list.
#[test]
fn a_cross_file_function_type_keeps_a_union_return() {
    let value = cross_file_function_type_hover(
        "export const unionCallback: (value: string) => string | undefined = (value) => value;\n",
        "unionCallback",
    );
    assert!(
        value.contains("```ets\nconst unionCallback: (value: string) => string | undefined\n```"),
        "the union return survives after the arrow: {value:?}"
    );
}

/// **Contract.** Nested generic parameters remain balanced and the generic
/// return after the arrow is preserved.
#[test]
fn a_cross_file_function_type_keeps_a_nested_generic_return() {
    let value = cross_file_function_type_hover(
        "export const nestedCallback: (values: Array<Map<string, number[]>>) => \
         Promise<Array<Map<string, number[]>>> = (values) => Promise.resolve(values);\n",
        "nestedCallback",
    );
    assert!(
        value.contains(
            "```ets\nconst nestedCallback: (values: Array<Map<string, number[]>>) => \
             Promise<Array<Map<string, number[]>>>\n```"
        ),
        "the nested generic parameter and return both survive: {value:?}"
    );
}

/// **Contract.** Nested function-type arrows do not close their enclosing
/// parameter group, so the outer return survives after the real declaration
/// boundary.
#[test]
fn a_cross_file_function_type_keeps_a_nested_function_return() {
    let value = cross_file_function_type_hover(
        "export const nestedFunctionCallback:\n\
           (handler: (value: number) => string) => number =\n\
           handler => handler(1);\n",
        "nestedFunctionCallback",
    );
    assert!(
        value.contains(
            "```ets\nconst nestedFunctionCallback: \
             (handler: (value: number) => string) => number\n```"
        ),
        "the nested function parameter and outer return both survive: {value:?}"
    );
    assert!(
        !value.contains("handler(1)"),
        "the initializer remains outside the declaration headline: {value:?}"
    );
}

// -------------------------------------------------------- failure contracts

const ABSENT: &str = "entry/src/main/ets/pages/absent.ets";

const ABSENT_TEXT: &str = "import missing from './nowhere';\nconst total = missing + 1;\n";

/// **Contract.** An import binding that does **not** resolve keeps today's
/// import-statement hover (kind `Import` plus the module specifier) from the
/// binding token and from its use site alike — the same in-file fallback
/// `definition` performs. A position that names no identifier (string
/// content, whitespace) answers `None`: hover never invents a target.
#[test]
fn an_unresolvable_import_keeps_the_import_binding_hover() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let absent = project.open(ABSENT, ABSENT_TEXT);
    let snapshot = project.snapshot();

    // The specifier resolves to nothing: definition falls back to the binding.
    assert_eq!(
        definition(&snapshot, &absent, position_of(ABSENT_TEXT, "missing", 0)),
        Some(location(&absent, ABSENT_TEXT, "missing", 0)),
        "definition falls back to the in-file binding"
    );
    let binding =
        "```ets\nimport missing from \"./nowhere\"\n```\n\ndeclared at line 0, character 7";
    assert_eq!(
        hover_value(&snapshot, &absent, position_of(ABSENT_TEXT, "missing", 0)),
        binding,
        "the binding token keeps the import hover"
    );
    assert_eq!(
        hover_value(&snapshot, &absent, position_of(ABSENT_TEXT, "missing", 1)),
        binding,
        "and so does the use site"
    );

    // Inside the string literal and on the whitespace between `=` and
    // `missing`: no identifier, no hover.
    for position in [
        position_of(ABSENT_TEXT, "nowhere", 0),
        lsp_types::Position {
            line: 1,
            character: 13,
        },
    ] {
        assert_eq!(
            hover(&snapshot, &absent, position),
            None,
            "no identifier at {position:?}"
        );
    }
}

// ---------------------------------------------------------------- the budget

/// **Contract.** The navigation attempt never pre-empts the ArkUI fallbacks.
/// With no SDK present (`SdkModel::empty()`) a bare `Column` with a trailing
/// body resolves nowhere, and hover still answers the ArkUI component
/// summary — the fallback runs *after* the navigation answer, not instead of
/// it. A name that resolves nowhere at all still answers `None`: no
/// declaration is ever invented.
#[test]
fn the_arkui_fallback_runs_after_an_empty_navigation_answer() {
    let source = "@Component\nstruct Page {\n  build() {\n    Column() {\n      Text('a')\n    }\n    .width(1)\n  }\n}\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let page = project.open("entry/src/main/ets/pages/arkui.ets", source);
    let snapshot = project.snapshot();

    assert_eq!(
        hover_value(&snapshot, &page, position_of(source, "Column", 0)),
        "```ets\nArkUI component Column\n```\n\n\
         trailing body: present\n\
         attributes (1): width\n\
         component: @Component struct Page",
        "the component summary survives an empty navigation answer"
    );
    // `Text('a')` has no trailing body, so it is not a component and has no
    // declaration either.
    assert_eq!(
        hover(&snapshot, &page, position_of(source, "Text", 0)),
        None,
        "no declaration and no component summary is `None`"
    );
}

/// **Contract.** Over a preloaded snapshot, two consecutive hover calls on a
/// cross-file use site read nothing from the provider: `provider_reads()`
/// stays at zero. The closed declaring file is answered from the frozen
/// inputs through the snapshot, never `std::fs` in the query path.
#[test]
fn cross_file_hover_reads_no_provider_twice_in_a_row() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open(INDEX, INDEX_TEXT);
    project.write(HELPERS, HELPERS_TEXT);
    let snapshot = project.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload froze the fixture"
    );

    let use_site = position_of(INDEX_TEXT, "helper", 1);
    let expected = "```ets\nconst helper\n```\n\ndeclared at line 0, character 13 in helpers.ets";
    assert_eq!(hover_value(&snapshot, &index, use_site), expected);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the first cross-file hover reads no provider"
    );
    assert_eq!(hover_value(&snapshot, &index, use_site), expected);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "and a repeated hover does not read again"
    );
}

// ----------------------------------------------------------------- SDK path

const SDK_ROOT: &str = "/hover-sdk/sdk";
const SDK_ETS: &str = "/hover-sdk/project/entry/src/main/ets";
const SDK_PAGE: &str = "/hover-sdk/project/entry/src/main/ets/page.ets";
const SDK_KIT: &str = "/hover-sdk/sdk/openharmony/ets/kits/@kit.FakeKit.d.ts";
const SDK_IMPL: &str = "/hover-sdk/sdk/openharmony/ets/api/@ohos.impl.d.ts";

const SDK_PAGE_TEXT: &str =
    "import { forwarded } from '@kit.FakeKit';\nconst total = forwarded + 1;\n";
const SDK_KIT_TEXT: &str = "import { forwarded } from '@ohos.impl';\nexport { forwarded };\n";
const SDK_IMPL_TEXT: &str = "export declare const forwarded: number;\n";

/// **Contract.** A parameter or nested binding shadows the module surface and
/// projects through the type it carries. Member hover therefore follows the
/// same ambient/SDK declaration as the receiver expression, including a
/// namespace-qualified annotation read in the binding's own file.
#[test]
fn a_typed_lexical_receiver_projects_to_its_ambient_member() {
    const SDK: &str = "/hover-lexical-receiver/sdk";
    const TYPES: &str = "/hover-lexical-receiver/sdk/openharmony/ets/component/types.d.ts";
    const BLE: &str = "/hover-lexical-receiver/sdk/openharmony/ets/api/@ohos.bluetooth.ble.d.ts";
    const PAGE: &str = "/hover-lexical-receiver/project/entry/src/main/ets/pages/Index.ets";
    const TYPES_TEXT: &str = "\
declare interface GestureEvent {
  offsetY: number;
}
declare interface String {
  padStart(maxLength: number): string;
}
declare interface Array<T> {
  readonly length: number;
}
declare interface T {
  shadowed: string;
}
";
    const BLE_TEXT: &str = "\
declare namespace constant {
  enum ProfileConnectionState {
    DISCONNECTED
  }
}
declare namespace ble {
  type ProfileConnectionState = constant.ProfileConnectionState;
  interface BLEConnectionChangeState {
    state: ProfileConnectionState;
  }
}
export default ble;
";
    const PAGE_TEXT: &str = "\
import ble from '@ohos.bluetooth.ble';
function pan(event: GestureEvent) {
  return event.offsetY;
}
function changed(state: ble.BLEConnectionChangeState) {
  return state.state;
}
function padded(value: string) {
  return value.padStart(2);
}
function size(values: number[]) {
  return values.length;
}
function generic<T>(value: T) {
  return value.shadowed;
}
";

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(TYPES, TYPES_TEXT)
        .add_file(BLE, BLE_TEXT)
        .add_file(PAGE, PAGE_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK)));
    let project = single_module_project(
        Path::new("/hover-lexical-receiver/project"),
        Path::new("/hover-lexical-receiver/project/entry/src/main/ets"),
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "hover-lexical-receiver",
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let mut transaction = arkts_lsp::base_db::InputTransaction::new();
    transaction.set_file(TYPES, Arc::from(TYPES_TEXT), None, None);
    transaction.set_file(BLE, Arc::from(BLE_TEXT), None, None);
    host.apply(transaction);
    let page_uri = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(
        page_uri.clone(),
        Path::new(PAGE),
        1,
        PAGE_TEXT,
    ));
    let snapshot = host.snapshot();
    let parse_before = snapshot.parse_cache().stats();
    let semantic_before = snapshot.semantic_cache().stats();

    let gesture = hover_value(&snapshot, &page_uri, position_of(PAGE_TEXT, "offsetY", 0));
    let parse_after_gesture = snapshot.parse_cache().stats();
    let semantic_after_gesture = snapshot.semantic_cache().stats();
    assert!(
        gesture.contains("(property) GestureEvent.offsetY: number"),
        "{gesture}"
    );
    let bluetooth = hover_value(&snapshot, &page_uri, position_of(PAGE_TEXT, "state", 2));
    assert!(
        bluetooth
            .contains("(property) BLEConnectionChangeState.state: constant.ProfileConnectionState"),
        "{bluetooth}"
    );
    let string = hover_value(&snapshot, &page_uri, position_of(PAGE_TEXT, "padStart", 0));
    assert!(
        string.contains("(method) String.padStart(maxLength: number): string"),
        "{string}"
    );
    let array = hover_value(&snapshot, &page_uri, position_of(PAGE_TEXT, "length", 0));
    assert!(
        array.contains("(property) Array<number>.length: number"),
        "{array}"
    );
    let shadowed = hover(&snapshot, &page_uri, position_of(PAGE_TEXT, "shadowed", 0));
    assert!(
        shadowed.is_none(),
        "a generic parameter shadows a same-named ambient type: {shadowed:?}"
    );
    let parse_after = snapshot.parse_cache().stats();
    let semantic_after = snapshot.semantic_cache().stats();
    assert_eq!(parse_before.entries, 0);
    assert_eq!(semantic_before.entries, 0);
    assert_eq!(
        parse_after.entries, 3,
        "the page and both declaration files are parsed once"
    );
    assert_eq!(
        semantic_after.lowering_builds, 3,
        "each parsed file is lowered once"
    );
    assert_eq!(
        semantic_after.binder_builds, 3,
        "each parsed file is bound once"
    );
    assert_eq!(semantic_after.evictions, 0);
    assert_eq!(semantic_after.superseded, 0);
    assert_eq!(semantic_after.private_builds, 0);
    assert!(
        semantic_after.lowering_hits > semantic_after_gesture.lowering_hits,
        "later member requests reuse the resident lowering"
    );
    assert!(
        parse_after.hits > parse_after_gesture.hits,
        "later member requests reuse the resident parses"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "both member answers use the frozen input"
    );
}

/// **Contract.** An SDK-shaped declaration reached from a project import: the
/// page imports `@kit.FakeKit`, whose sibling file re-exports a binding it
/// imported from `@ohos.impl`. Hover describes the declaration in the closed
/// `@ohos.impl.d.ts` (its own file name and kind), which Definition reaches
/// from the import binding. The answer comes from the frozen inputs — the
/// temporary SDK is read only through `SdkModel::load` over `MemLoaderIo`.
#[test]
fn sdk_kit_barrel_hover_describes_the_closed_declaration() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_PAGE, SDK_PAGE_TEXT)
        .add_file(SDK_KIT, SDK_KIT_TEXT)
        .add_file(SDK_IMPL, SDK_IMPL_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.resolve_package("@kit.FakeKit").is_some(),
        "the temporary SDK indexes the kit"
    );
    assert!(
        sdk.resolve_package("@ohos.impl").is_some(),
        "and the implementation declaration"
    );
    let project = single_module_project(
        Path::new("/hover-sdk/project"),
        Path::new(SDK_ETS),
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "crossfile-hover-sdk",
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
    host.preload_project();
    let page_uri = path_to_uri(Path::new(SDK_PAGE));
    host.open(Document::from_path(
        page_uri.clone(),
        Path::new(SDK_PAGE),
        1,
        SDK_PAGE_TEXT,
    ));
    let snapshot = host.snapshot();

    assert!(
        snapshot.document(&page_uri).is_some(),
        "the page is the open anchor"
    );
    for closed in [SDK_KIT, SDK_IMPL] {
        assert!(
            snapshot.document(&path_to_uri(Path::new(closed))).is_none(),
            "{closed} is closed"
        );
        assert!(
            snapshot.file_input(Path::new(closed)).is_some(),
            "{closed} is a frozen input"
        );
    }
    assert_eq!(snapshot.provider_reads(), 0, "the preload froze the SDK");

    let use_site = position_of(SDK_PAGE_TEXT, "forwarded", 1);
    let impl_uri = path_to_uri(Path::new(SDK_IMPL));
    assert_eq!(
        definition(&snapshot, &page_uri, use_site),
        Some(location(&page_uri, SDK_PAGE_TEXT, "forwarded", 0)),
        "definition at the use names the local import binding"
    );
    assert_eq!(
        definition(
            &snapshot,
            &page_uri,
            position_of(SDK_PAGE_TEXT, "forwarded", 0)
        ),
        Some(location(&impl_uri, SDK_IMPL_TEXT, "forwarded", 0)),
        "definition reaches the implementation declaration"
    );
    assert_eq!(
        hover_value(&snapshot, &page_uri, use_site),
        "```ets\nconst forwarded: number\n```\n\ndeclared at line 0, character 21 in @ohos.impl.d.ts\n\ntype: number",
        "hover describes the declaration and types the binding from its \
         annotation, through the closed SDK file's surface"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the SDK hover reads no provider"
    );
}

// ------------------------------------------------- ambient SDK member (S5b)

const AMBIENT_SDK: &str = "/hover-ambient/sdk";
const AMBIENT_TEXT_DTS: &str = "/hover-ambient/sdk/openharmony/ets/component/text.d.ts";
const AMBIENT_PAGE: &str = "/hover-ambient/project/entry/src/main/ets/pages/Index.ets";

const AMBIENT_TEXT_DTS_TEXT: &str = "declare const Text: TextInterface;\n\
                                     declare interface TextInterface {\n\
                                       (content?: string): TextAttribute;\n\
                                     }\n\
                                     declare class TextAttribute {\n\
                                       fontSize(value: number): TextAttribute;\n\
                                     }\n";
const AMBIENT_PAGE_TEXT: &str =
    "@Component\nstruct Page {\n  build() {\n    Text('x').fontSize(12)\n  }\n}\n";

/// **Contract.** A component attribute the SDK declares resolves to a real
/// declaration in a closed `.d.ts`, and that declaration wins over the
/// synthesized ArkUI attribute summary: hover on `.fontSize` describes
/// `TextAttribute.fontSize`, the same location `definition` answers. The
/// summary still answers when the module graph names nothing (see the
/// empty-SDK test above), so this is a precedence refinement, not a
/// replacement.
#[test]
fn an_ambient_sdk_attribute_wins_over_the_arkui_summary() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(AMBIENT_TEXT_DTS, AMBIENT_TEXT_DTS_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(AMBIENT_SDK)));
    let project = single_module_project(
        Path::new("/hover-ambient/project"),
        Path::new("/hover-ambient/project/entry/src/main/ets"),
        &[],
        SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        "crossfile-hover-ambient",
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    // Publish the ambient component file as a frozen input (the S5b fixture
    // convention): the query must read it from the snapshot, not the provider.
    let mut transaction = arkts_lsp::base_db::InputTransaction::new();
    transaction.set_file(
        AMBIENT_TEXT_DTS,
        Arc::from(AMBIENT_TEXT_DTS_TEXT),
        None,
        None,
    );
    host.apply(transaction);
    let page_uri = path_to_uri(Path::new(AMBIENT_PAGE));
    host.open(Document::from_path(
        page_uri.clone(),
        Path::new(AMBIENT_PAGE),
        1,
        AMBIENT_PAGE_TEXT,
    ));
    let snapshot = host.snapshot();

    let at = position_of(AMBIENT_PAGE_TEXT, "fontSize", 0);
    let text_uri = path_to_uri(Path::new(AMBIENT_TEXT_DTS));
    assert_eq!(
        definition(&snapshot, &page_uri, at),
        Some(location(&text_uri, AMBIENT_TEXT_DTS_TEXT, "fontSize", 0)),
        "definition reaches the SDK attribute member"
    );
    assert_eq!(
        hover_value(&snapshot, &page_uri, at),
        "```ets\n(method) TextAttribute.fontSize(value: number): TextAttribute\n```\n\n\
         declared at line 5, \
         character 0 in text.d.ts",
        "the resolved SDK member wins over the ArkUI attribute summary, rendered from its \
         declaration signature"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the ambient attribute hover reads no provider"
    );
}

// ---------------------------------------- transitive re-export provenance

/// ** review.** A re-exported symbol that resolves into a package's
/// nested dependency must name that nested file, not a bare `index.d.ts`: the
/// owner's entry and the transitive declaration share a file name, so the
/// package-relative path is the only unambiguous location line.
#[test]
fn a_transitive_reexport_hover_names_the_nested_package_path() {
    const TOP_TEXT: &str = "export { innerFn } from 'innerpkg';\n";
    const INNER_TEXT: &str = "export const innerFn = 1;\n";
    const PAGE_TEXT: &str = "import { innerFn } from 'top';\nconst total = innerFn;\n";

    let mut project = Project::new(&[ModuleSpec {
        name: "entry",
        dir: "entry/src/main/ets",
        source_root: "entry/src/main/ets",
        oh_modules: vec!["oh_modules"],
    }]);
    let page = project.open("entry/src/main/ets/pages/main.ets", PAGE_TEXT);
    project.write(
        "oh_modules/top/oh-package.json5",
        r#"{ name: "top", version: "1.0.0", types: "index.d.ts", dependencies: { innerpkg: "1.0.0" } }"#,
    );
    project.write("oh_modules/top/index.d.ts", TOP_TEXT);
    project.write(
        "oh_modules/top/oh_modules/innerpkg/oh-package.json5",
        r#"{ name: "innerpkg", version: "1.0.0", types: "index.d.ts" }"#,
    );
    project.write("oh_modules/top/oh_modules/innerpkg/index.d.ts", INNER_TEXT);
    let snapshot = project.snapshot();

    let use_site = position_of(PAGE_TEXT, "innerFn", 1);
    let value = hover_value(&snapshot, &page, use_site);
    assert!(
        value.ends_with("in top/oh_modules/innerpkg/index.d.ts"),
        "the nested declaration is named by its package-relative path: {value}"
    );
    assert!(
        !value.ends_with("in index.d.ts"),
        "the bare file name would be ambiguous: {value}"
    );
    assert!(
        value.contains("```ets\nconst innerFn\n```"),
        "the headline still describes the declaration: {value}"
    );
}

#[test]
fn static_module_specifier_hover_uses_the_resolved_target() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let text = "import './dep';\nconst plain = './dep';\n";
    project.write(
        "entry/src/main/ets/pages/dep.ets",
        "export const value = 1;",
    );
    let uri = project.open("entry/src/main/ets/pages/main.ets", text);
    let snapshot = project.snapshot();
    let position = position_of(text, "dep", 0);
    let value = hover_value(&snapshot, &uri, position);
    let value = value.replace('\\', "/");
    assert!(
        value.contains("module ") && value.contains("/pages/dep.ets"),
        "{value}"
    );
    assert!(hover(&snapshot, &uri, position_of(text, "dep", 1)).is_none());
}

// ------------------------------------------------------- keyword references
//
// A reserved word names no symbol of its own, but `new` and `export default`
// name the declaration they introduce. The official server answers those
// positions from that declaration, and native now reads the same target token,
// so the hover is not empty. The range covers the target token, which is the
// name the answer describes.

#[test]
fn hover_on_the_new_keyword_names_the_constructed_type() {
    let source =
        "class Widget {\n  constructor(readonly size: number) {}\n}\nconst made = new Widget(1);\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    let new_keyword = position_of(source, "new", 0);
    let answer = hover(&snapshot, &uri, new_keyword).expect("hover answers");
    assert_eq!(
        answer.range,
        Some(range_of(source, "Widget", 1)),
        "the range covers the constructed name, not the keyword"
    );
    assert!(
        hover_value(&snapshot, &uri, new_keyword).contains("class Widget"),
        "the keyword answers at its declaration"
    );
}

#[test]
fn hover_on_new_resolves_a_qualified_generic_callee() {
    let source = "namespace ui {\n  export class Box<T> {\n    constructor(readonly value: T) {}\n  }\n}\nconst boxed = new ui.Box<number>(1);\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    let value = hover_value(&snapshot, &uri, position_of(source, "new", 0));
    assert!(value.contains("class Box"), "{value}");
}

#[test]
fn hover_on_export_default_names_the_exported_value() {
    let source = "class Widget {}\nexport default Widget;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    let value = hover_value(&snapshot, &uri, position_of(source, "default", 0));
    assert!(value.contains("class Widget"), "{value}");
    let value = hover_value(&snapshot, &uri, position_of(source, "export", 0));
    assert!(value.contains("class Widget"), "{value}");
}

#[test]
fn a_switch_default_is_not_an_export() {
    let source = "function pick(value: number) {\n  switch (value) {\n    default:\n      return value;\n  }\n}\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert!(hover(&snapshot, &uri, position_of(source, "default", 0)).is_none());
}

// --------------------------------------------------------- intrinsic values

#[test]
fn hover_on_undefined_names_the_ecmascript_global() {
    let source = "const value = undefined;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert_eq!(
        hover_value(&snapshot, &uri, position_of(source, "undefined", 0)),
        "```ets\nvar undefined\n```"
    );
}

#[test]
fn a_member_named_undefined_is_not_the_global() {
    let source = "const holder = { size: 1 };\nconst value = holder.undefined;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    let member = lsp_types::Position {
        line: 1,
        character: 22,
    };
    assert!(hover(&snapshot, &uri, member).is_none());
}

#[test]
fn hover_on_undefined_in_a_type_annotation_stays_silent() {
    let source = "let profile: undefined | Box = undefined;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert!(hover(&snapshot, &uri, position_of(source, "undefined", 0)).is_none());
}

#[test]
fn hover_on_an_initializer_undefined_names_the_global() {
    let source = "let profile: undefined | Box = undefined;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert_eq!(
        hover_value(&snapshot, &uri, position_of(source, "undefined", 1)),
        "```ets\nvar undefined\n```"
    );
}

#[test]
fn a_type_alias_undefined_is_not_the_global() {
    let source = "type Maybe = undefined | Box;\nlet value: Maybe = undefined;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert!(hover(&snapshot, &uri, position_of(source, "undefined", 0)).is_none());
    assert_eq!(
        hover_value(&snapshot, &uri, position_of(source, "undefined", 1)),
        "```ets\nvar undefined\n```"
    );
}

#[test]
fn an_as_assertion_undefined_is_not_the_global() {
    let source = "const value: Object = 1;\nconst asserted = value as undefined;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert!(hover(&snapshot, &uri, position_of(source, "undefined", 0)).is_none());
}

#[test]
fn a_type_argument_undefined_is_not_the_global() {
    let source = "function read<T>(value: T): T {\n  return value;\n}\nconst read = read<undefined>(undefined);\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert!(hover(&snapshot, &uri, position_of(source, "undefined", 0)).is_none());
}

#[test]
fn a_member_of_any_reports_the_intrinsic_any() {
    let source = "let value: any = 1;\nconst read = value.member;\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert_eq!(
        hover_value(&snapshot, &uri, position_of(source, "member", 0)),
        "```ets\nany\n```"
    );
}

#[test]
fn a_member_of_an_unreadable_receiver_stays_silent() {
    let source = "function read(value: Unresolved) {\n  return value.member;\n}\n";
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let uri = project.open(INDEX, source);
    let snapshot = project.snapshot();
    assert!(hover(&snapshot, &uri, position_of(source, "member", 0)).is_none());
}
