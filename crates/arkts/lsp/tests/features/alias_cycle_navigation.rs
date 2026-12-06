//! Navigation over receivers whose written type is an alias cycle.
//!
//! `definition`, `references`, `documentHighlight` and `rename` all read the
//! caret through `Navigation::anchor`, which proves a member receiver against
//! the **written result annotation** of the called declaration. That reader
//! follows `type X = …` aliases; before the cycle guard a self-referencing
//! alias (`type A = A`) made the walk recurse without a base case and the
//! process died with `fatal runtime error: stack overflow`.
//!
//! The guard is a cycle fact, not a deeper budget: a declaration site already
//! on the alias path refuses the proof, exactly as the SDK member surface's
//! `AliasWalk` refuses it. Both properties are pinned here:
//!
//! * fail closed — the four queries answer no declaration, no occurrences and
//!   no edit on the self-referencing and two-node cycles, in one file and
//!   across files;
//! * no over-refusal — a legal alias chain (`type A = B; type B = Box`) still
//!   answers the member, so the guard keys on the declaration site and not on
//!   the spelling.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::coords::range_of;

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
            config_digest: "alias-cycle".to_string(),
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

fn location(uri: &str, source: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of(source, needle, occurrence),
    }
}

/// Every query the issue names, on the same token, must fail closed: no
/// declaration, no references, no highlights and no edit.
fn assert_fails_closed(snapshot: &AnalysisSnapshot, uri: &str, source: &str, occurrence: usize) {
    let at = position_of(source, "box", occurrence);
    assert_eq!(
        definition(snapshot, uri, at),
        None,
        "definition must not crash or answer a declaration"
    );
    assert_eq!(
        references(snapshot, uri, at, true),
        Vec::new(),
        "references must be empty"
    );
    assert_eq!(
        document_highlight(snapshot, uri, at),
        Vec::new(),
        "documentHighlight must be empty"
    );
    let renamed = rename(snapshot, uri, at, "renamed");
    assert!(
        matches!(renamed, Ok(None) | Err(_)),
        "rename must refuse the edit rather than answer a partial one: {renamed:?}"
    );
}

// ---------------------------------------------------------------------------
// The issue's own input
// ---------------------------------------------------------------------------

const SELF_ALIAS: &str = r#"class Box {
  box(): number { return 1; }
}
type A = A;
function makeHolder(): A { return null!; }
const x = makeHolder().box;
"#;

#[test]
fn self_referencing_alias_receiver_fails_closed_without_recursing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", SELF_ALIAS);
    let snapshot = project.snapshot();
    assert_fails_closed(&snapshot, &index, SELF_ALIAS, 1);
}

// ---------------------------------------------------------------------------
// The same cycle in its two-node and cross-file spellings
// ---------------------------------------------------------------------------

const TWO_NODE_CYCLE: &str = r#"class Box {
  box(): number { return 1; }
}
type A = B;
type B = A;
function makeHolder(): A { return null!; }
const x = makeHolder().box;
"#;

#[test]
fn two_node_alias_cycle_fails_closed_without_recursing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", TWO_NODE_CYCLE);
    let snapshot = project.snapshot();
    assert_fails_closed(&snapshot, &index, TWO_NODE_CYCLE, 1);
}

const CROSS_FILE_INDEX: &str =
    "import { makeHolder } from './holder';\nconst x = makeHolder().box;\n";
const CROSS_FILE_HOLDER: &str = "class Box {\n  box(): number { return 1; }\n}\ntype A = A;\nexport function makeHolder(): A { return null!; }\n";

#[test]
fn self_alias_in_another_file_fails_closed_without_recursing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", CROSS_FILE_INDEX);
    project.open("entry/src/main/ets/pages/holder.ets", CROSS_FILE_HOLDER);
    let snapshot = project.snapshot();
    assert_fails_closed(&snapshot, &index, CROSS_FILE_INDEX, 0);
}

// ---------------------------------------------------------------------------
// Cross-file cycle input: a.ets A = B and b.ets B = A
//
// The receiver path (`value_producing_type_start`) deliberately follows only
// same-file aliases; an imported alias is `ResolvedTypeName::Other`, so this
// fixture pins the **fail-closed/no-crash** boundary of the four queries, not
// the cycle walk itself. The alias walk is exercised by the contextual test
// `cross_file_alias_cycle_context_refuses` (view annotates with `A`), which
// follows A -> B -> A through imports and is stopped by `AliasWalk`.
// ---------------------------------------------------------------------------

const CYCLE_A: &str = "import { B } from './b';\nexport type A = B;\n";
const CYCLE_B: &str = "import { A } from './a';\nexport type B = A;\n";
const CYCLE_HOLDER: &str = "import { A } from './a';\nclass Box {\n  box(): number { return 1; }\n}\nexport function makeHolder(): A { return null!; }\n";
const CYCLE_INDEX: &str = "import { makeHolder } from './holder';\nconst x = makeHolder().box;\n";

#[test]
fn cross_file_alias_cycle_receiver_path_fails_closed_without_recursing() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", CYCLE_INDEX);
    project.open("entry/src/main/ets/pages/a.ets", CYCLE_A);
    project.open("entry/src/main/ets/pages/b.ets", CYCLE_B);
    project.open("entry/src/main/ets/pages/holder.ets", CYCLE_HOLDER);
    let snapshot = project.snapshot();
    assert_fails_closed(&snapshot, &index, CYCLE_INDEX, 0);
}

// ---------------------------------------------------------------------------
// A legal alias chain keeps answering
// ---------------------------------------------------------------------------

const LEGAL_CHAIN: &str = r#"class Box {
  box(): number { return 1; }
}
type A = B;
type B = Box;
function makeHolder(): A { return null!; }
const x = makeHolder().box;
"#;

#[test]
fn legal_alias_chain_still_answers_the_member() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let index = project.open("entry/src/main/ets/pages/Index.ets", LEGAL_CHAIN);
    let snapshot = project.snapshot();
    let at = position_of(LEGAL_CHAIN, "box", 1);
    assert_eq!(
        definition(&snapshot, &index, at),
        Some(location(&index, LEGAL_CHAIN, "box", 0)),
        "a legal alias chain still names the member's own declaration"
    );
    let references = references(&snapshot, &index, at, true);
    assert_eq!(
        references,
        vec![
            location(&index, LEGAL_CHAIN, "box", 0),
            location(&index, LEGAL_CHAIN, "box", 1),
        ],
        "the declaration and the access remain one symbol"
    );
    let highlights = document_highlight(&snapshot, &index, at);
    assert_eq!(highlights.len(), 2, "both spellings stay highlighted");
    let renamed = rename(&snapshot, &index, at, "renamed").expect("rename answers");
    let edits = renamed
        .expect("the legal chain still renames")
        .changes
        .expect("workspace edit has changes")
        .remove(&index.parse().expect("valid URI"))
        .expect("the declaring file is edited");
    assert_eq!(edits.len(), 2, "declaration and access are rewritten");
    assert!(edits.iter().all(|edit| edit.new_text == "renamed"));
}
