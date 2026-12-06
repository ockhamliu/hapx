//! Cross-file import completion over a hermetic temporary project (gap plan
//! task package N6, first slice: cross-file candidates + fuzzy matching).
//!
//! A temporary HarmonyOS-style project is written to a tempdir and opened in
//! an [`AnalysisHost`]; the main file is an open document, dependencies are
//! open or closed on disk. `completion` is driven through the same entry
//! point the server dispatch uses. Cross-file candidates are identified by
//! their `documentation` (the module specifier note — the only items that
//! carry one), so assertions distinguish them from scope symbols and
//! keywords without depending on private item fields.
//!
//! Because the query-phase module graph no longer reads the filesystem, a
//! *closed* dependency is invisible until a load publishes it: a test whose
//! real point needs a closed dependency's exports calls
//! [`Project::publish`](Project::publish) (the bounded closure
//! `load_reachable`), exactly as the production server preloads at
//! `initialize`. Open dependencies need no publication — the editor overlay
//! is the graph's first layer.
//!
//! Coverage per the repository test contract and task N6's scenario list:
//! * success — relative-path and package exports appear as candidates with
//!   their specifier note, exports of open-but-unimported documents appear,
//!   case-insensitive prefix and scattered-subsequence matches appear;
//! * boundary — candidate order is deterministic (already-imported files
//!   first, then same-project relative paths, then `oh_modules` packages;
//!   contiguous matches before scattered ones, ties by label), same-name
//!   conflicts deduplicate, no suggestions inside an import statement, a
//!   locally bound name is never suggested twice;
//! * failure — no reachable files or an empty export table silently yield
//!   no candidates (never a panic);
//! * recovery — a corrupted dependency file does not block the main file's
//!   completion;
//! * bounded collection — exports of closed files outside the dependency
//!   closure never appear (no whole-project scan), locked with a large
//!   fixture.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::semantics::{
    Absent, DeclarationSet, Members, PARTIAL_IMPORT_BINDING, Semantics,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::lsp_projection::to_lsp_range;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ItemKind;
use arkts_lsp::text::uri_to_path;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::{offset_of, position_at, range_of};

// ---------------------------------------------------------------- fixture

/// A temporary project with explicit modules, written and opened hermetically.
/// Closed dependencies are invisible to the frozen query graph until a load
/// publishes them ([`Project::publish`](Project::publish)).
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
            config_digest: "crossfile-completion".to_string(),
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
        self.write(rel, text);
        let path = self.root().join(rel);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Write `rel` under the project root without opening it: the file
    /// exists on disk only, the state a closed dependency has.
    fn write(&self, rel: &str, text: &str) {
        let path = self.root().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
    }

    /// The absolute path of `rel`: the spelling `load_reachable` seeds take.
    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.root().join(rel)
    }

    /// Publish the import closure reachable from `seeds`, exactly as the
    /// production server's `initialize` does for the request it serves.
    ///
    /// The query-phase module graph reads only the open documents and the
    /// frozen inputs a load already published — it has no provider seam at all
    /// — so a *closed* dependency (written with [`write`](Self::write), never
    /// opened) is invisible to `completion` until it is published.
    /// `load_reachable` is the bounded, closure-only publication: it never
    /// claims the whole project is loaded, so the
    /// `closed_files_outside_the_dependency_closure_are_never_scanned` fixture
    /// keeps proving that unreachable files stay unscanned.
    fn publish(&mut self, seeds: &[&str]) {
        let paths: Vec<std::path::PathBuf> = seeds.iter().map(|rel| self.path(rel)).collect();
        self.host.load_reachable(&paths);
    }

    /// Overwrite an already opened file with an LSP full change.
    fn rewrite(&mut self, rel: &str, text: &str) -> String {
        self.write(rel, text);
        let uri = path_to_uri(&self.root().join(rel));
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
        uri
    }

    fn snapshot(&self) -> AnalysisSnapshot {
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

    fn with_oh_modules(
        name: &'static str,
        dir: &'static str,
        oh_modules: &'static str,
    ) -> ModuleSpec {
        ModuleSpec {
            name,
            dir,
            source_root: dir,
            oh_modules: vec![oh_modules],
        }
    }
}

// ---------------------------------------------------------------- helpers

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`helper(): number`, `anchor: 0`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

/// The completion items whose label names the declaration `label`.
fn items_named<'a>(
    items: &'a [lsp_types::CompletionItem],
    label: &str,
) -> Vec<&'a lsp_types::CompletionItem> {
    items
        .iter()
        .filter(|item| label_head(&item.label) == label)
        .collect()
}

/// The labels of the cross-file candidates (the items carrying the module
/// specifier note in their documentation), in item order.
fn cross_file_labels(items: &[lsp_types::CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .filter(|item| item.documentation.is_some())
        .map(|item| label_head(&item.label))
        .collect()
}

/// The documentation note of the single cross-file candidate named `label`.
fn documentation_of<'a>(items: &'a [lsp_types::CompletionItem], label: &str) -> &'a str {
    let notes = items_named(items, label)
        .into_iter()
        .filter_map(|item| match &item.documentation {
            Some(lsp_types::Documentation::String(note)) => Some(note.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(notes.len(), 1, "one specifier note for {label}");
    notes[0]
}

// divergence: same signature as arkts_lsp_test_support::coords::position_at_end, but the body means something the shared one must not.
/// LSP position at the end of the source (the caret after a trailing
/// identifier).
fn position_at_end(source: &str) -> lsp_types::Position {
    position_at(source, source.len())
}

// ---------------------------------------------------------------------------
// Success: exports of reachable files and open documents appear
// ---------------------------------------------------------------------------

const MAIN_OPEN: &str = "import { anchor } from './helpers';\nconst probe = hel";
const HELPERS: &str =
    "export const anchor = 0;\nexport function helper(): number {\n  return 1;\n}\n";
const EXTRA: &str = "export const extraName = 1;\n";

#[test]
fn reachable_export_and_open_document_export_appear_as_candidates() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_OPEN);
    project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // Open but never imported: still a candidate source (an open document).
    project.open("entry/src/main/ets/pages/extra.ets", EXTRA);
    // Publish the `./helpers` closure so the imported file is reached through
    // its specifier (note `./helpers`) rather than as a plain open document
    // (note `helpers.ets`).
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    // Prefix `hel`: the exported `helper` is offered with the specifier note
    // of the file it comes from.
    let items = completion(&snapshot, &main, position_at_end(MAIN_OPEN));
    assert_eq!(cross_file_labels(&items), ["helper"]);
    assert_eq!(documentation_of(&items, "helper"), "from './helpers'");
    let helper = items_named(&items, "helper")[0];
    assert_eq!(
        helper.kind,
        Some(lsp_types::CompletionItemKind::FUNCTION),
        "the export's declaration kind is preserved"
    );

    // Prefix `extra`: only the open, unimported document's export matches;
    // its note names the file (no import specifier exists for it).
    let rewritten = "import { anchor } from './helpers';\nconst probe = extra";
    let uri = project.rewrite("entry/src/main/ets/pages/main.ets", rewritten);
    let items = completion(&project.snapshot(), &uri, position_at_end(rewritten));
    assert_eq!(cross_file_labels(&items), ["extraName"]);
    // The candidate comes from a module the catalog can spell from the caret
    // file, so the note is the verified specifier (not the file name), and the
    // item carries the import edit that accepts it.
    assert_eq!(documentation_of(&items, "extraName"), "from './extra'");
    let extra = items_named(&items, "extraName")[0];
    let edit = text_edit_of(extra);
    assert_eq!(edit.new_text, "extraName");
    let additional = extra
        .additional_text_edits
        .as_ref()
        .expect("an auto-import item carries the import edit");
    assert_eq!(additional.len(), 1);
    assert_eq!(
        additional[0].new_text,
        "import { extraName } from './extra';\n"
    );
}

// ---------------------------------------------------------------------------
// Success: case-insensitive prefix and scattered subsequence matches
// ---------------------------------------------------------------------------

#[test]
fn cross_file_candidates_match_case_insensitively_and_by_subsequence() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    project.open("entry/src/main/ets/pages/main.ets", "const probe = x");
    project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);

    // Case-insensitive prefix: `HEL` offers `helper`. No import statement
    // exists in this fixture, so the note names the file itself.
    let upper = "const probe = HEL";
    let uri = project.rewrite("entry/src/main/ets/pages/main.ets", upper);
    let items = completion(&project.snapshot(), &uri, position_at_end(upper));
    assert_eq!(cross_file_labels(&items), ["helper"]);
    assert_eq!(documentation_of(&items, "helper"), "from './helpers'");

    // Scattered subsequence: `hpr` skips through h..p..r of `helper`.
    let scattered = "const probe = hpr";
    let uri = project.rewrite("entry/src/main/ets/pages/main.ets", scattered);
    let items = completion(&project.snapshot(), &uri, position_at_end(scattered));
    assert_eq!(cross_file_labels(&items), ["helper"]);
}

// ---------------------------------------------------------------------------
// Boundary: candidate order is deterministic across tiers and match quality
// ---------------------------------------------------------------------------

/// The already-imported file `./direct` ranks first, the transitively
/// reached relative file `./rel` second, the transitively reached package
/// `simple` last; every name matches the prefix with the same quality.
const MAIN_TIERS: &str = "import { base } from './direct';\nconst probe = eta";
const DIRECT: &str = "import { relayed } from './rel';\nimport { packed } from 'simple';\nexport const base = 1;\nexport const zeta = 2;\n";
const REL: &str = "export const relayed = 1;\nexport const beta = 3;\n";
const SIMPLE: &str = "export const packed = 1;\nexport const aeta = 4;\n";

#[test]
fn candidates_rank_imported_files_then_relative_paths_then_packages() {
    let mut project = Project::new(&[ModuleSpec::with_oh_modules(
        "entry",
        "entry/src/main/ets",
        "oh_modules",
    )]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_TIERS);
    // Closed dependencies reachable through the import graph (and, for the
    // package, through the oh_modules root).
    project.write("entry/src/main/ets/pages/direct.ets", DIRECT);
    project.write("entry/src/main/ets/pages/rel.ets", REL);
    project.write("oh_modules/simple/index.ets", SIMPLE);
    // The package is declared by the module, so its exports are direct
    // candidates.
    project.write(
        "entry/src/main/ets/oh-package.json5",
        r#"{ name: "entry", dependencies: { simple: "1.0.0" } }"#,
    );
    // The closure walk follows `direct.ets` to `rel.ets` and resolves the
    // package entry, publishing every candidate file.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_TIERS));
    assert_eq!(cross_file_labels(&items), ["zeta", "beta", "aeta"]);
    assert_eq!(documentation_of(&items, "zeta"), "from './direct'");
    assert_eq!(documentation_of(&items, "beta"), "from './rel'");
    assert_eq!(documentation_of(&items, "aeta"), "from 'simple'");
    for label in ["zeta", "beta", "aeta"] {
        assert_eq!(
            items_named(&items, label)[0].kind,
            Some(lsp_types::CompletionItemKind::CONSTANT)
        );
    }
    // Repeated queries on the same snapshot are byte-identical.
    assert_eq!(
        completion(&snapshot, &main, position_at_end(MAIN_TIERS)),
        items
    );
}

/// Prefix matches of different quality order prefix, then contiguous
/// substring, then scattered subsequence; fuzzy ties sort by label.
const MAIN_FUZZY: &str = "import { anchor } from './words';\nconst probe = hel";
const WORDS: &str = "export const anchor = 0;\nexport const helper = 1;\nexport const cahel = 2;\nexport const xhel = 3;\nexport const zabhel = 4;\nexport const hxel = 5;\n";

#[test]
fn fuzzy_matches_rank_prefix_then_substring_then_subsequence() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_FUZZY);
    project.write("entry/src/main/ets/pages/words.ets", WORDS);
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_FUZZY));
    // `helper` is a case-insensitive prefix match, `cahel`/`xhel`/`zabhel`
    // contain `hel` contiguously (ties by label), `hxel` only scatters it.
    assert_eq!(
        cross_file_labels(&items),
        ["helper", "cahel", "xhel", "zabhel", "hxel"]
    );
}

// ---------------------------------------------------------------------------
// Boundary: same-name conflicts deduplicate, import clauses stay quiet
// ---------------------------------------------------------------------------

const MAIN_SHADOW: &str = "import { twin } from './a';\nconst helper = 1;\nconst probe = hel";
const A: &str = "export const twin = 1;\nexport const helper = 2;\n";

#[test]
fn locally_bound_names_are_never_suggested_twice() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_SHADOW);
    project.write("entry/src/main/ets/pages/a.ets", A);
    // Publish `a.ets` so the local binding really suppresses a discovered
    // export, instead of there being no export to suppress.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    // `helper` is bound locally: the scope symbol is offered once and the
    // same-named export of a.ets does not duplicate it.
    let items = completion(&snapshot, &main, position_at_end(MAIN_SHADOW));
    assert_eq!(items_named(&items, "helper").len(), 1);
    let helper = items_named(&items, "helper")[0];
    assert_eq!(helper.documentation, None, "the local binding wins");
    assert_eq!(helper.detail.as_deref(), Some("const"));
}

const MAIN_IMPORT_CARET: &str = "import { hel } from './helpers';\nconst probe = 1;";
const HELPERS_B: &str =
    "export const helper = 1;\nexport const antler = 2;\nexport const anything = 3;\n";

#[test]
fn an_import_clause_completes_the_modules_own_exports_and_never_auto_imports() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_IMPORT_CARET);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS_B);
    // Publish the dependency so the clause's own specifier resolves to a module
    // whose surface the catalog holds.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    // The caret inside `{ hel| }` is an imported-name position: the module the
    // clause's **own specifier** names is the surface, so `helper` is offered
    // — as a replacement in this clause, without an additional import.
    let offset = offset_of(MAIN_IMPORT_CARET, "hel", 0) + "hel".len();
    let at_start = completion(
        &snapshot,
        &main,
        position_at(MAIN_IMPORT_CARET, offset - "hel".len()),
    );
    let mut start_labels: Vec<&str> = at_start
        .iter()
        .map(|item| label_head(&item.label))
        .collect();
    start_labels.sort_unstable();
    assert_eq!(
        start_labels,
        ["antler", "anything", "helper"],
        "the leading edge has typed no name and lists the complete module surface"
    );
    let start_edit = text_edit_of(
        at_start
            .iter()
            .find(|item| label_head(&item.label) == "anything")
            .expect("the leading-edge candidate"),
    );
    assert_eq!(
        start_edit.range,
        lsp_types::Range::new(
            position_at(MAIN_IMPORT_CARET, offset - "hel".len()),
            position_at(MAIN_IMPORT_CARET, offset)
        ),
        "an empty prefix still carries the complete token replacement range"
    );

    let items = completion(&snapshot, &main, position_at(MAIN_IMPORT_CARET, offset));
    assert_eq!(
        items
            .iter()
            .map(|item| label_head(&item.label))
            .collect::<Vec<_>>(),
        ["helper"],
        "the clause's own module surface answers, and only it"
    );
    let edit = text_edit_of(&items[0]);
    assert_eq!(edit.new_text, "helper");
    let additional = items[0]
        .additional_text_edits
        .as_ref()
        .expect("the completed clause needs no additional import");
    assert!(additional.is_empty());
    assert_eq!(
        edit.range,
        lsp_types::Range::new(
            position_at(MAIN_IMPORT_CARET, offset - 3),
            position_at(MAIN_IMPORT_CARET, offset)
        )
    );
    let mut applied = MAIN_IMPORT_CARET.to_string();
    applied.replace_range(offset - 3..offset, &edit.new_text);
    assert_eq!(
        applied,
        "import { helper } from './helpers';\nconst probe = 1;"
    );

    // The auto-import path is a different context: a caret in the clause's
    // **default** position must not offer the remote surface as an import of
    // the caret's own module.
    let default_caret = "import hel from './helpers';\nconst probe = 1;";
    let uri = project.rewrite("entry/src/main/ets/pages/main.ets", default_caret);
    let offset = offset_of(default_caret, "hel", 0) + 3;
    let items = completion(
        &project.snapshot(),
        &uri,
        position_at(default_caret, offset),
    );
    assert!(
        items
            .iter()
            .all(|item| item.additional_text_edits.is_none()),
        "no auto-import edit is offered for a clause name: {items:#?}"
    );
}

// ---------------------------------------------------------------------------
// Failure: no reachable files / empty export table
// ---------------------------------------------------------------------------

const MAIN_LONELY: &str = "const probe = zzz";

#[test]
fn no_reachable_files_yield_no_candidates_without_panicking() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_LONELY);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_LONELY));
    assert!(items.is_empty(), "nothing matches and nothing is reachable");
    assert_eq!(
        completion(&snapshot, &main, position_at_end(MAIN_LONELY)),
        items,
        "repeated queries are identical"
    );
}

const MAIN_BARE: &str = "import { missing } from './bare';\nconst probe = hid";
const BARE: &str = "const hidden = 1;\n";

#[test]
fn an_empty_export_table_yields_no_candidates_without_panicking() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_BARE);
    // Reachable on disk but exports nothing: `hidden` must not leak. Publish
    // it so "reachable" is true and the empty export table is the reason.
    project.write("entry/src/main/ets/pages/bare.ets", BARE);
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_BARE));
    assert!(items.is_empty(), "unexported names are not suggested");
}

// ---------------------------------------------------------------------------
// Failure: import-bound receivers infer unknown — no member invention
// ---------------------------------------------------------------------------

const MAIN_IMPORTED_RECEIVER: &str = "import { helper } from './helpers';\nconst probe = helper.";

#[test]
fn an_imported_receiver_completes_no_members() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_IMPORTED_RECEIVER);
    project.write("entry/src/main/ets/pages/helpers.ets", HELPERS);
    // Publish the dependency so the imported binding is a real cross-file
    // candidate; the receiver is still `unknown` and gains no members.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    // The import binding infers `unknown` in the body model (cross-file
    // typing is out of scope): `helper.` stays silent — the imported file's
    // exports are never reinterpreted as members of the binding, and the
    // member context never consults cross-file candidates at all.
    assert!(
        completion(&snapshot, &main, position_at_end(MAIN_IMPORTED_RECEIVER)).is_empty(),
        "an unknown receiver must not gain members"
    );
}

// ---------------------------------------------------------------------------
// Recovery: a corrupted dependency does not block the main file
// ---------------------------------------------------------------------------

const MAIN_CORRUPT: &str =
    "import { junk } from './corrupted';\nimport { ok } from './sound';\nconst probe = sal";
const CORRUPTED: &str = "const const const (((\nfunction {{{";
const SOUND: &str = "export const ok = 1;\nexport const salvage = 2;\n";

#[test]
fn a_corrupted_dependency_does_not_block_completion() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_CORRUPT);
    project.write("entry/src/main/ets/pages/corrupted.ets", CORRUPTED);
    project.write("entry/src/main/ets/pages/sound.ets", SOUND);
    // Both dependencies are closed: publish the closure so the corrupted file
    // is parsed (to no exports) and the sound one is a candidate.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    // The corrupted file parses to no exports; the healthy file's export is
    // still offered and nothing panics.
    let items = completion(&snapshot, &main, position_at_end(MAIN_CORRUPT));
    assert_eq!(cross_file_labels(&items), ["salvage"]);
    assert_eq!(documentation_of(&items, "salvage"), "from './sound'");
}

// ---------------------------------------------------------------------------
// Bounded collection: no whole-project scan
// ---------------------------------------------------------------------------

const MAIN_BIG: &str =
    "import { anchor0 } from './near0';\nimport { anchor1 } from './near1';\nconst probe = a";
const NEAR0: &str = "export const anchor0 = 0;\nexport const nearA = 1;\n";
const NEAR1: &str = "export const anchor1 = 2;\nexport const nearB = 3;\n";

#[test]
fn closed_files_outside_the_dependency_closure_are_never_scanned() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_BIG);
    project.write("entry/src/main/ets/pages/near0.ets", NEAR0);
    project.write("entry/src/main/ets/pages/near1.ets", NEAR1);
    // A large set of closed files that main never imports and that are not
    // open: bounded collection must not reach them.
    for index in 0..24 {
        project.write(
            &format!("entry/src/main/ets/far/far{index}.ets"),
            &format!("export const far{index} = {index};\n"),
        );
    }
    // `load_reachable` publishes only the closure of the two direct imports
    // (it never claims project completeness and never enumerates the source
    // root), so the `far` files stay unpublished and unscannable.
    project.publish(&["entry/src/main/ets/pages/main.ets"]);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_BIG));
    // Every far name contains an `a` and would match; none may appear.
    assert!(
        items
            .iter()
            .all(|item| !label_head(&item.label).starts_with("far")),
        "unreachable closed files leaked into the candidates"
    );
    // Only the two direct dependencies contribute.
    assert_eq!(cross_file_labels(&items), ["nearA", "nearB"]);
    assert_eq!(documentation_of(&items, "nearA"), "from './near0'");
    assert_eq!(documentation_of(&items, "nearB"), "from './near1'");
    // Deterministic across repeated queries.
    assert_eq!(
        completion(&snapshot, &main, position_at_end(MAIN_BIG)),
        items
    );
}

// ---------------------------------------------------------------------------
// Boundary: an empty prefix keeps the pure source order, no cross-file items
// ---------------------------------------------------------------------------

const MAIN_EMPTY: &str =
    "const alpha = 1;\nconst beta = 2;\nimport { anchor } from './helpers';\nconst probe = ";

#[test]
fn an_empty_prefix_yields_no_cross_file_items_and_keeps_source_order() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", MAIN_EMPTY);
    project.open("entry/src/main/ets/pages/helpers.ets", HELPERS);
    let snapshot = project.snapshot();

    let items = completion(&snapshot, &main, position_at_end(MAIN_EMPTY));
    // With no prefix the export tables are not consulted at all: no item
    // carries the cross-file specifier note.
    assert!(
        items.iter().all(|item| item.documentation.is_none()),
        "an empty prefix must not pull in cross-file candidates"
    );
    // The scope symbols (import bindings included) keep their source order.
    let labels: Vec<&str> = items.iter().map(|item| label_head(&item.label)).collect();
    let alpha = labels
        .iter()
        .position(|label| *label == "alpha")
        .expect("alpha");
    let beta = labels
        .iter()
        .position(|label| *label == "beta")
        .expect("beta");
    let anchor = labels
        .iter()
        .position(|label| *label == "anchor")
        .expect("anchor");
    assert!(
        alpha < beta && beta < anchor,
        "source order kept: {labels:?}"
    );
}

// ---------------------------------------------------------------------------
// Boundary: same-named exports of different modules are different candidates
// ---------------------------------------------------------------------------

const A_DUP: &str = "export const dup = 1;\n";
const B_DUP: &str = "export const dup = 2;\nexport const other = 3;\n";

#[test]
fn same_named_exports_of_different_modules_are_both_offered() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main = project.open("entry/src/main/ets/pages/main.ets", "const probe = du");
    project.open("entry/src/main/ets/pages/a.ets", A_DUP);
    project.open("entry/src/main/ets/pages/b.ets", B_DUP);
    let snapshot = project.snapshot();

    // Both open files export `dup`. They are **different modules**, so both
    // candidates survive: a client that dropped one by label would make the
    // other unreachable. The label is the same, the source note and the edit
    // distinguish them.
    let items = completion(&snapshot, &main, position_at_end("const probe = du"));
    assert_eq!(cross_file_labels(&items), ["dup", "dup"]);
    let notes: Vec<&str> = items_named(&items, "dup")
        .into_iter()
        .filter_map(|item| item.documentation.as_ref())
        .map(|documentation| match documentation {
            lsp_types::Documentation::String(note) => note.as_str(),
            other => panic!("a source note is a string, got {other:?}"),
        })
        .collect();
    assert_eq!(notes, ["from './a'", "from './b'"]);
    let imports: Vec<String> = items_named(&items, "dup")
        .into_iter()
        .map(|item| {
            item.additional_text_edits.as_ref().expect("an import edit")[0]
                .new_text
                .clone()
        })
        .collect();
    assert_eq!(
        imports,
        [
            "import { dup } from './a';\n".to_string(),
            "import { dup } from './b';\n".to_string()
        ]
    );
}

/// The single `textEdit` of an item, as a plain edit (an item whose text edit
/// is an `InsertReplaceEdit` would answer nothing here on purpose).
fn text_edit_of(item: &lsp_types::CompletionItem) -> lsp_types::TextEdit {
    match item.text_edit.as_ref() {
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => edit.clone(),
        other => panic!("a plain text edit is expected, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Cross-feature identity: completion / hover / definition
// ---------------------------------------------------------------------------

const IDENTITY_LIB: &str = "export class Box {\n  run(x: number): void {}\n}\nexport function choose(): number {\n  return 1;\n}\n";
const IDENTITY_MAIN: &str = "import { Box as Renamed, choose as pick, absent } from './lib';\nimport * as ns from './lib';\nconst box: Renamed = new Renamed();\nbox.run(1);\nconst chosen = pick();\nfunction shadow() {\n  const pick = 1;\n  return pick;\n}\n";

/// A completion candidate, the hover over the same spelling and its definition
/// answer one declaration: the imported alias, the member it reaches across the
/// file, and the local that shadows the alias.
#[test]
fn completion_hover_and_definition_share_one_identity() {
    let mut project = Project::new(&[ModuleSpec::module("entry", "entry/src/main/ets")]);
    let main_uri = project.open("entry/src/main/ets/pages/main.ets", IDENTITY_MAIN);
    let lib_uri = project.open("entry/src/main/ets/pages/lib.ets", IDENTITY_LIB);
    let snapshot = project.snapshot();

    // Member completion on `box.` (the alias `Renamed` reaches `Box`).
    let member_at = offset_of(IDENTITY_MAIN, "box.run", 0) + "box.".len();
    let items = completion(&snapshot, &main_uri, position_at(IDENTITY_MAIN, member_at));
    assert!(
        items
            .iter()
            .any(|item| item.filter_text.as_deref() == Some("run")),
        "the member completion offers run: {:?}",
        items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );
    // The candidate is the facade's own member handle, not a parallel row.
    let graph = ModuleGraph::new(&snapshot);
    let main_file = graph.load_uri(&main_uri).expect("the open main loads");
    let facade = Semantics::with_graph(&snapshot, &graph);
    let Members::Set(members) = facade.members_of_name(&main_file, "box") else {
        panic!("the receiver's type has a member surface");
    };
    let run_member = members
        .members()
        .iter()
        .find(|member| member.name() == "run")
        .expect("the facade names run");
    let run_item = items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("run"))
        .expect("the completion names run");
    assert_eq!(
        run_item.detail.as_deref(),
        Some(run_member.detail()),
        "the candidate renders the facade member's own detail"
    );
    assert_eq!(run_item.kind, Some(lsp_types::CompletionItemKind::METHOD));
    assert_eq!(
        run_member.kind(),
        ItemKind::Function,
        "the facade handle is the same declaration the candidate renders"
    );
    let run_at = offset_of(IDENTITY_MAIN, "box.run", 0) + "box.".len();
    let run_definition = definition(&snapshot, &main_uri, position_at(IDENTITY_MAIN, run_at))
        .expect("the member use defines the SDK/project member");
    assert_eq!(run_definition.uri.as_str(), lib_uri);
    assert_eq!(run_definition.range, range_of(IDENTITY_LIB, "run", 0));
    let lib_file = graph.load_uri(&lib_uri).expect("the lib loads");
    assert_eq!(
        to_lsp_range(&lib_file.document, run_member.site().name_range),
        run_definition.range,
        "the facade member's site is the definition's target token"
    );
    assert_eq!(
        snapshot.path(run_member.site().file),
        uri_to_path(&lib_uri),
        "and its file is the declaring file"
    );
    let run_hover = hover(&snapshot, &main_uri, position_at(IDENTITY_MAIN, run_at))
        .expect("the member use hovers its declaration");
    assert!(
        matches!(&run_hover.contents, lsp_types::HoverContents::Markup(markup) if markup.value.contains("run")),
        "the member hover names run: {run_hover:?}"
    );

    // The imported alias `pick`: completion offers it, definition reaches
    // `choose`, hover names the declaration the alias binds.
    let alias_at = offset_of(IDENTITY_MAIN, "pick", 1);
    let items = completion(&snapshot, &main_uri, position_at(IDENTITY_MAIN, alias_at));
    assert!(
        items.iter().any(|item| label_head(&item.label) == "pick"),
        "the alias is offered as a scope name"
    );
    let alias_definition = definition(&snapshot, &main_uri, position_at(IDENTITY_MAIN, alias_at))
        .expect("the alias use defines the imported declaration");
    assert_eq!(alias_definition.uri.as_str(), lib_uri);
    assert_eq!(alias_definition.range, range_of(IDENTITY_LIB, "choose", 0));
    let pick_binding = main_file
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "pick")
        .expect("the fixture imports pick");
    let DeclarationSet::One(imported) = facade.import_binding_def(&main_file, pick_binding) else {
        panic!("the import binding resolves to one declaration");
    };
    assert_eq!(
        imported.version(),
        facade.version(),
        "the imported Def is minted in the facade's generation"
    );
    assert_eq!(
        facade.def_at_name(imported.site()),
        Some(imported.clone()),
        "the imported Def round-trips through the site rule"
    );
    let absent_binding = main_file
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "absent")
        .expect("the fixture imports an unresolved name");
    assert_eq!(
        facade.import_binding_def(&main_file, absent_binding),
        DeclarationSet::Absent(Absent::NoBinding),
        "an unresolved named import fails closed"
    );
    let namespace_binding = main_file
        .tree
        .imports
        .iter()
        .find(|binding| binding.binding == "ns")
        .expect("the fixture imports a whole module");
    assert_eq!(
        facade.import_binding_def(&main_file, namespace_binding),
        DeclarationSet::Absent(Absent::Partial(PARTIAL_IMPORT_BINDING)),
        "a whole-module target has no declaration site to path"
    );
    let lib_decl = graph.load_uri(&lib_uri).expect("the lib loads");
    assert_eq!(
        to_lsp_range(&lib_decl.document, imported.site().name_range),
        range_of(IDENTITY_LIB, "choose", 0),
        "the facade import-binding query answers the imported declaration's own token"
    );
    let alias_hover = hover(&snapshot, &main_uri, position_at(IDENTITY_MAIN, alias_at))
        .expect("the alias use hovers the declaration");
    assert!(
        matches!(&alias_hover.contents, lsp_types::HoverContents::Markup(markup) if markup.value.contains("choose")),
        "the alias hover names the declaration it binds: {alias_hover:?}"
    );

    // Inside `shadow`, the local `pick` shadows the import: the same label
    // resolves to the local declaration, not to `choose`.
    let local_at = offset_of(IDENTITY_MAIN, "pick", 3);
    let local_definition = definition(&snapshot, &main_uri, position_at(IDENTITY_MAIN, local_at))
        .expect("the local use defines the local declaration");
    assert_eq!(local_definition.uri.as_str(), main_uri);
    assert_eq!(local_definition.range, range_of(IDENTITY_MAIN, "pick", 2));
    let items = completion(&snapshot, &main_uri, position_at(IDENTITY_MAIN, local_at));
    assert!(
        items.iter().any(|item| label_head(&item.label) == "pick"),
        "the shadowing local is offered as the scope name"
    );
}
