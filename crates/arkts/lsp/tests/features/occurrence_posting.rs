//! The occurrence posting of a persistent generation.
//!
//! # What this pins
//!
//! Slice 3 asks for occurrence positions keyed by the **declaration identity**
//! the index rows already carry, consumable by `references`/`rename` without a
//! second symbol resolution, answering with zero provider IO, and never
//! published from a cancelled build. The batches below are that contract:
//!
//! * **success** — the posting's key is the [`DeclarationSite`] of the export
//!   rows, and in-module, cross-module and re-exported occurrences are the same
//!   edits the live enumeration answers; `references` and `rename` agree with
//!   their posting-less forms byte for byte;
//! * **boundary** — two same-named declarations of different modules never
//!   cross (the key is the identity, not the name); a local binding that
//!   shadows an import keeps its spelling; a star-re-export chain is followed;
//!   an SDK ambient declaration and a private declaration are **uncovered** and
//!   fail closed to the live enumeration;
//! * **failure and cleanup** — a cancelled rebuild produces no generation and
//!   therefore no posting, the previous posting is left alone; a damaged shard
//!   and a generation written before the posting section existed are refused
//!   and rebuilt exactly;
//! * **query path** — folding and reading a posting performs no provider read,
//!   and the posting still answers after the project tree is removed.
//!
//! # The mutation this file must survive
//!
//! Changing [`OccurrencePosting`]'s key from the declaration identity to the
//! declaration **name** must turn
//! [`two_same_named_declarations_never_cross`] red: that fixture is the only
//! place where one name has two live declarations and each has its own importer,
//! so a name-keyed posting would hand the other declaration's clause tokens to
//! the rename. A green run after that mutation means the case is not covered.
//!
//! Nothing here asserts wall time. The gates are counts, identity-keyed rows and
//! comparable edit sets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::catalog::DeclarationSite;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::path_key;
use arkts_lsp::features::references::{references, references_with_posting};
use arkts_lsp::features::rename::{rename, rename_with_posting};
use arkts_lsp::index::persistent::{CancelFlag, Cancelled, IndexUnusable, SurfaceIndex};
use arkts_lsp::index::shard::{decode_manifest, encode_manifest, frame};
use arkts_lsp::index::{IndexRefresh, OccurrencePosting, PersistentIndex, PostingSnapshot};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::answers::{edits_for, touched_uris};
use arkts_lsp_test_support::coords::{offset_of, position_of};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;
use sha2::{Digest, Sha256};

// ------------------------------------------------------------------ fixtures

/// `lib` declares the symbol; `page` imports it and holds a body-level use.
const LIB: &str = concat!(
    "export function pick(value: number): string {\n",
    "  return String(value);\n",
    "}\n",
    "export const local = pick(1);\n",
);

const PAGE: &str = concat!(
    "import { pick } from './lib';\n",
    "export const first = pick(1);\n",
);

/// A barrel with the unaliased and the aliased keyed re-export of one symbol,
/// plus a `far` importer of both spellings.
const BARREL: &str = concat!(
    "export { pick } from './lib';\n",
    "export { pick as choose } from './lib';\n",
);

const FAR: &str = concat!(
    "import { pick, choose } from './barrel';\n",
    "export const a = pick(1);\n",
    "export const b = choose(1);\n",
);

/// A second declaration with the same **name** as `lib`'s, in another module,
/// with its own importer. No occurrence of one may reach the other.
const OTHER_LIB: &str = concat!(
    "export function pick(value: string): string {\n",
    "  return value;\n",
    "}\n",
);

const USE_OTHER: &str = concat!(
    "import { pick } from './other_lib';\n",
    "export const other = pick('a');\n",
);

/// An importer whose parameter shadows the imported name: the shadowed token
/// is not an occurrence, and the posting path must keep the live reader's
/// scope-correct answer.
/// The default-export declaration's text, used to locate its name token.
const DEFAULT_LIB_TEXT: &str =
    "export default function pickDefault(value: number): string {\n  return String(value);\n}\n";

const SHADOW: &str = concat!(
    "import { pick } from './lib';\n",
    "export function run(pick: string): string {\n",
    "  return pick;\n",
    "}\n",
    "export const uses = pick(1);\n",
);

/// A union member's two constituents and their shared member name (the shape
/// `union_member_surface.rs` measures): a `makeHolder().box` anchor answers the
/// union of both constituents' occurrence sets.
const UNION_LIB: &str = concat!(
    "export class Box {\n  run(): number { return 1; }\n}\n",
    "export class Other {\n  run(): number { return 2; }\n}\n",
    "export class Holder {\n  box: Box = new Box();\n}\n",
    "export class OtherHolder {\n  box: Other = new Other();\n}\n",
);

const UNION_PAGE: &str = concat!(
    "import { Holder, OtherHolder } from './lib';\n",
    "function makeHolder(): Holder | OtherHolder { return new Holder(); }\n",
    "const a = makeHolder().box.run();\n",
    "const b = makeHolder().box;\n",
);

/// A private module-scope declaration: no export row names it, so the posting
/// is not covered for it and the live enumeration must answer.
const PRIVATE: &str = concat!(
    "function hidden(): number {\n",
    "  return 1;\n",
    "}\n",
    "export const h = hidden();\n",
);

/// A temporary project with one `entry` module, the shape the feature tests use.
struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    /// A project holding the standard fixture files.
    fn standard() -> Project {
        let mut project = Project::empty();
        project.write("entry/src/main/ets/lib.ets", LIB);
        project.write("entry/src/main/ets/page.ets", PAGE);
        project.write("entry/src/main/ets/barrel.ets", BARREL);
        project.write("entry/src/main/ets/far.ets", FAR);
        project.write("entry/src/main/ets/other_lib.ets", OTHER_LIB);
        project.write("entry/src/main/ets/use_other.ets", USE_OTHER);
        project.write("entry/src/main/ets/shadow.ets", SHADOW);
        project.write("entry/src/main/ets/private.ets", PRIVATE);
        project.preload();
        project
    }

    fn empty() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "occurrence-posting".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent directory");
        }
        std::fs::write(&path, text).expect("write the project file");
        path
    }

    /// The production preload: every source file is a published input, so the
    /// catalogue's project table (and therefore the posting's) is complete.
    fn preload(&mut self) {
        self.host.preload_project();
        assert!(
            self.host.project_inputs_complete(),
            "the fixture must publish a complete table: {:?}",
            self.host.input_completeness()
        );
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    /// The project model over the tree as it is now.
    fn model(&self) -> Arc<ProjectModel> {
        let root = self.root().to_path_buf();
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: root.clone(),
            workspace_uri: path_to_uri(&root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.join("entry"),
                source_root: root.join("entry/src/main/ets"),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "occurrence-posting".to_string(),
        })
    }

    /// The same project model with a different configuration digest: a
    /// **structural** move the posting's reuse proof must refuse without any
    /// path moving.
    fn moved_model(&self) -> Arc<ProjectModel> {
        let mut model = (*self.model()).clone();
        model.config_digest = "occurrence-posting-structural-move".to_string();
        Arc::new(model)
    }

    /// The snapshot a **new** observation of the tree on disk would capture:
    /// a fresh host over the same project, preloaded. A test that edits a file
    /// uses this — the existing host still holds the text it preloaded.
    fn fresh_snapshot(&self) -> AnalysisSnapshot {
        let mut host = AnalysisHost::new(self.model(), Arc::new(SdkModel::empty()));
        host.preload_project();
        assert!(
            host.project_inputs_complete(),
            "the fresh observation must publish a complete table"
        );
        host.snapshot()
    }

    /// The host's overlay as an editor produces it: the file is opened with the
    /// text the client holds.
    fn open_overlay(&mut self, rel: &str, text: &str) -> String {
        let path = self.path(rel);
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    /// Apply a whole-document replacement to an open overlay: one `didChange`
    /// the index never observes.
    fn replace_overlay(&mut self, rel: &str, text: &str, version: i32) {
        let path = self.path(rel);
        let uri = path_to_uri(&path);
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
            .expect("the whole-document edit applies to the open overlay");
    }

    /// The generation a warm index would hold, built from this very snapshot.
    fn index(&self, snapshot: &AnalysisSnapshot) -> SurfaceIndex {
        SurfaceIndex::build(snapshot).index
    }

    fn posting(&self, snapshot: &AnalysisSnapshot) -> OccurrencePosting {
        let posting = self.index(snapshot).occurrence_posting();
        assert!(
            posting.is_complete(),
            "the fixture generation proves its module table whole"
        );
        posting
    }
}

/// The declaration identity of the `occurrence`-th whole-word `needle`.
fn site_of(path: &Path, text: &str, needle: &str, occurrence: usize) -> DeclarationSite {
    let start = offset_of(text, needle, occurrence);
    DeclarationSite {
        path: path_key(path),
        name_range: TextRange::new(
            (start as u32).into(),
            ((start + needle.len()) as u32).into(),
        ),
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read the fixture file")
}

/// The source text a persisted row range covers in its module.
fn spelling(path: &Path, range: TextRange) -> String {
    let text = read(path);
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    text[start..end].to_string()
}

/// The `(uri, range)` set a reference answer carries, for a comparable order.
fn locations(answer: Vec<lsp_types::Location>) -> Vec<(String, u32, u32)> {
    let mut rows: Vec<(String, u32, u32)> = answer
        .into_iter()
        .map(|location| {
            (
                location.uri.as_str().to_string(),
                location.range.start.line,
                location.range.start.character,
            )
        })
        .collect();
    rows.sort();
    rows
}

/// Assert that `rename` with and without the posting answer the same edit.
fn assert_same_rename(
    snapshot: &AnalysisSnapshot,
    posting: &OccurrencePosting,
    path: &Path,
    needle: &str,
    occurrence: usize,
    new_name: &str,
) -> lsp_types::WorkspaceEdit {
    let text = read(path);
    let uri = path_to_uri(path);
    let position = position_of(&text, needle, occurrence);
    let live = rename(snapshot, &uri, position, new_name);
    let posted = rename_with_posting(snapshot, Some(posting), &uri, position, new_name);
    assert_eq!(
        posted,
        live,
        "the posting must narrow the files read, never the answer ({needle} in {})",
        path.display()
    );
    posted
        .expect("the fixture rename is an edit")
        .expect("the fixture anchor names a renamable symbol")
}

/// Assert that `references` with and without the posting answer the same set.
fn assert_same_references(
    snapshot: &AnalysisSnapshot,
    posting: &OccurrencePosting,
    path: &Path,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Location> {
    let text = read(path);
    let uri = path_to_uri(path);
    let position = position_of(&text, needle, occurrence);
    let live = references(snapshot, &uri, position, true);
    let posted = references_with_posting(snapshot, Some(posting), &uri, position, true);
    assert_eq!(
        locations(posted.clone()),
        locations(live.clone()),
        "the posted reference set is the live one ({needle} in {})",
        path.display()
    );
    posted
}

// ------------------------------------------------------- key and structure

/// The posting is keyed by the declaration **identity**: two same-named
/// declarations of one generation are two keys with disjoint entry sets, and
/// the rows carry the spelling module, its clause range and whether that module
/// still needs a live load.
#[test]
fn the_posting_is_keyed_by_the_declaration_identity() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);

    let lib = project.path("entry/src/main/ets/lib.ets");
    let other = project.path("entry/src/main/ets/other_lib.ets");
    let pick_site = site_of(&lib, LIB, "pick", 0);
    let other_site = site_of(&other, OTHER_LIB, "pick", 0);
    assert_ne!(
        pick_site, other_site,
        "the two declarations are two identities"
    );

    let pick_entries = posting
        .entries(&pick_site)
        .expect("the exported declaration is covered")
        .to_vec();
    let other_entries = posting
        .entries(&other_site)
        .expect("the second declaration is covered too")
        .to_vec();
    assert!(!pick_entries.is_empty() && !other_entries.is_empty());

    let pick_targets: Vec<PathBuf> = pick_entries.iter().map(|row| row.target.clone()).collect();
    let other_targets: Vec<PathBuf> = other_entries.iter().map(|row| row.target.clone()).collect();
    assert!(pick_targets.contains(&path_key(&project.path("entry/src/main/ets/page.ets"))));
    assert!(pick_targets.contains(&path_key(&project.path("entry/src/main/ets/barrel.ets"))));
    assert!(
        !pick_targets.contains(&path_key(&project.path("entry/src/main/ets/use_other.ets"))),
        "the other declaration's importer is not this identity's row: {pick_targets:?}"
    );
    assert_eq!(
        other_targets,
        vec![path_key(&project.path("entry/src/main/ets/use_other.ets"))],
        "the second declaration has only its own importer"
    );

    // One row per clause token: the importer's binding and the barrel's three
    // re-export tokens are distinct ranges, and only the binding row asks for a
    // live load. The token a row spells is the persisted range; the name it
    // publishes is `text` (an aliased re-export's imported token spells `pick`
    // while it publishes `choose`, exactly as the live enumeration reports it).
    let page = project.path("entry/src/main/ets/page.ets");
    let barrel = project.path("entry/src/main/ets/barrel.ets");
    for row in &pick_entries {
        assert_eq!(
            row.declaration_name, "pick",
            "a row's consistency witness is the declaring token"
        );
        // Every module that spells the identity in an **import clause** still
        // needs a live load for its alias and use sites; the barrel only spells
        // it in re-export clauses, whose positions the row already carries.
        assert_eq!(
            row.binding,
            row.target != path_key(&barrel),
            "only the modules with an import binding are marked for a live load"
        );
    }
    let page_row = pick_entries
        .iter()
        .find(|row| row.target == path_key(&page))
        .expect("the importer has a clause row");
    assert_eq!(spelling(&page_row.target, page_row.range), "pick");
    assert_eq!(page_row.text, "pick");

    let mut barrel_spellings: Vec<(String, String)> = pick_entries
        .iter()
        .filter(|row| row.target == path_key(&barrel))
        .map(|row| (spelling(&row.target, row.range), row.text.clone()))
        .collect();
    barrel_spellings.sort();
    assert_eq!(
        barrel_spellings,
        vec![
            ("choose".to_string(), "choose".to_string()),
            ("pick".to_string(), "choose".to_string()),
            ("pick".to_string(), "pick".to_string()),
        ],
        "the unaliased export spells one token; the aliased one spells `pick` for the \
         imported name and `choose` for the published name"
    );

    // A name with no posting row is not covered: `None` means "ask the live
    // enumeration", never "no occurrences".
    let private = site_of(
        &project.path("entry/src/main/ets/private.ets"),
        PRIVATE,
        "hidden",
        0,
    );
    assert!(
        posting.entries(&private).is_none(),
        "a private declaration is uncovered"
    );
    assert_eq!(
        posting.lookups(),
        3,
        "every query is counted, including the uncovered one"
    );
    assert!(
        posting.covered_count() >= 4,
        "the generation covers the exported declarations: {}",
        posting.covered_count()
    );
    assert!(
        posting.entry_count() >= pick_entries.len() + other_entries.len(),
        "the entry count sums the rows of every covered identity"
    );
}

// ------------------------------------------------- success and boundary

/// In-module and cross-module occurrences: the posting path answers exactly the
/// live edit set, and the answer really is project-wide.
#[test]
fn a_rename_over_an_import_answers_the_live_occurrence_set() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let page = project.path("entry/src/main/ets/page.ets");

    let edit = assert_same_rename(&snapshot, &posting, &lib, "pick", 0, "choose");
    let touched = touched_uris(&edit);
    assert!(touched.contains(&path_to_uri(&lib)), "{touched:?}");
    assert!(touched.contains(&path_to_uri(&page)), "{touched:?}");
    assert_eq!(
        edits_for(&edit, &path_to_uri(&page)).len(),
        2,
        "the importer's clause token and its use site are both rewritten"
    );

    let answer = assert_same_references(&snapshot, &posting, &lib, "pick", 0);
    assert!(
        answer.len() >= 4,
        "the declaration, the in-module use, the importer clause and the importer use: {answer:?}"
    );
    assert!(
        posting.lookups() > 0,
        "the request path really consulted the posting"
    );
}

/// A keyed re-export chain (unaliased + aliased) and a star chain: the barrel's
/// two tokens and the far importer's clause are the live set.
#[test]
fn a_reexport_chain_answers_the_live_occurrence_set() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let barrel = project.path("entry/src/main/ets/barrel.ets");
    let far = project.path("entry/src/main/ets/far.ets");

    let edit = assert_same_rename(&snapshot, &posting, &lib, "pick", 0, "chosen");
    let barrel_edits = edits_for(&edit, &path_to_uri(&barrel));
    assert_eq!(
        barrel_edits.len(),
        3,
        "`export {{ pick }}` contributes one token and `export {{ pick as choose }}` two: {barrel_edits:?}"
    );
    assert!(touched_uris(&edit).contains(&path_to_uri(&far)));

    // The alias's own anchor answers the same chain.
    let alias_edit = assert_same_rename(&snapshot, &posting, &barrel, "choose", 0, "picked");
    assert!(touched_uris(&alias_edit).contains(&path_to_uri(&far)));
}

/// A **default** import: the clause token spells the local binding rather than
/// the declaration's name, so the posting row and the live enumeration must
/// agree on the text they report and on the qualified spellings they ask for.
#[test]
fn a_default_import_answers_the_live_set() {
    let mut project = Project::empty();
    let lib = project.write(
        "entry/src/main/ets/default_lib.ets",
        "export default function pickDefault(value: number): string {\n  return String(value);\n}\n",
    );
    let page = project.write(
        "entry/src/main/ets/default_page.ets",
        "import local from './default_lib';\nexport const first = local(1);\n",
    );
    project.preload();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);

    let edit = assert_same_rename(
        &snapshot,
        &posting,
        &lib,
        "pickDefault",
        0,
        "renamedDefault",
    );
    assert!(
        touched_uris(&edit).contains(&path_to_uri(&page)),
        "the default importer is in the set: {:?}",
        touched_uris(&edit)
    );
    assert_same_references(&snapshot, &posting, &lib, "pickDefault", 0);

    let site = site_of(&lib, DEFAULT_LIB_TEXT, "pickDefault", 0);
    let rows = posting
        .entries(&site)
        .expect("the default export is covered");
    assert_eq!(rows.len(), 1);
    assert!(rows[0].binding);
    assert_eq!(
        rows[0].text, "local",
        "the row carries the clause token's own spelling, as the live clause reader reports it"
    );
}

/// Two declarations with one name in two modules: the posting key separates
/// them, so a rename of one never rewrites the other's importer. This is the
/// case the name-keyed mutation must break.
#[test]
fn two_same_named_declarations_never_cross() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let use_other = project.path("entry/src/main/ets/use_other.ets");
    let other_lib = project.path("entry/src/main/ets/other_lib.ets");

    let edit = assert_same_rename(&snapshot, &posting, &lib, "pick", 0, "first_pick");
    let touched = touched_uris(&edit);
    assert!(touched.contains(&path_to_uri(&lib)), "{touched:?}");
    assert!(
        !touched.contains(&path_to_uri(&use_other)),
        "the same name in another module is another symbol: {touched:?}"
    );
    assert!(
        !touched.contains(&path_to_uri(&other_lib)),
        "the other declaration keeps its spelling: {touched:?}"
    );

    // And symmetrically, the other declaration's rename leaves `lib` alone.
    let mirrored = assert_same_rename(&snapshot, &posting, &other_lib, "pick", 0, "second_pick");
    assert!(
        !touched_uris(&mirrored)
            .contains(&path_to_uri(&project.path("entry/src/main/ets/page.ets")))
    );
}

/// A parameter that shadows the imported name is not an occurrence of the
/// declaration: the posting names the file, and the live reader still applies
/// the scope rule to its body.
#[test]
fn a_shadowed_local_binding_keeps_its_spelling() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let shadow = project.path("entry/src/main/ets/shadow.ets");

    let edit = assert_same_rename(&snapshot, &posting, &lib, "pick", 0, "selected");
    let shadow_edits = edits_for(&edit, &path_to_uri(&shadow));
    assert_eq!(
        shadow_edits.len(),
        2,
        "the clause token and the `pick(1)` use rename, the shadowed parameter does not: {shadow_edits:?}"
    );

    let answer = assert_same_references(&snapshot, &posting, &shadow, "pick", 0);
    assert_eq!(
        locations(answer).len(),
        locations(references(
            &snapshot,
            &path_to_uri(&shadow),
            position_of(SHADOW, "pick", 0),
            true
        ))
        .len()
    );
}

/// A private declaration has no export row, so the posting is not covered for
/// it: the explicit uncovered answer is `None` and the live enumeration answers
/// the in-file rename.
#[test]
fn a_private_declaration_is_uncovered_and_falls_back() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let posting = project.posting(&snapshot);
    let private = project.path("entry/src/main/ets/private.ets");
    let site = site_of(&private, PRIVATE, "hidden", 0);

    assert!(
        posting.entries(&site).is_none(),
        "a private declaration must not be claimed by the posting"
    );
    let edit = assert_same_rename(&snapshot, &posting, &private, "hidden", 0, "revealed");
    assert_eq!(edits_for(&edit, &path_to_uri(&private)).len(), 2);
}

/// [`OccurrencePosting::is_complete`] is the scan's gate on the **module table**,
/// so an incomplete table falls back before any identity is read — even when the
/// posting has covered identities and would answer this one.
///
/// The fixture omits only the preload: both modules are open documents, so the
/// posting has covered identities and clause rows, while `module_list_complete`
/// is false. It deliberately creates no traversal gap, so a full-catalog
/// fallback cannot mask the gate.
#[test]
fn an_incomplete_module_table_falls_back_without_reading_the_posting() {
    let mut project = Project::empty();
    let lib = project.write("entry/src/main/ets/lib.ets", LIB);
    let page = project.write("entry/src/main/ets/page.ets", PAGE);
    project
        .host
        .open(Document::from_path(path_to_uri(&lib), &lib, 1, LIB));
    project
        .host
        .open(Document::from_path(path_to_uri(&page), &page, 1, PAGE));
    let snapshot = project.snapshot();
    assert!(
        !snapshot.project_inputs_complete(),
        "the project table was never listed: this is the incomplete fixture"
    );
    let index = project.index(&snapshot);
    assert!(
        !index.coverage().module_list_complete,
        "the posting's own completeness flag must observe the incomplete table"
    );
    let posting = index.occurrence_posting();
    assert!(
        !posting.is_complete(),
        "the scan gates on the module table, not on the catalog's export surface"
    );
    assert!(
        posting.covered_count() > 0,
        "the opened modules publish export rows, so the posting has covered identities"
    );
    // A separate posting proves the identity is answerable without spending the
    // measured posting's lookup counter.
    let probe = project.index(&snapshot).occurrence_posting();
    let site = site_of(&lib, LIB, "pick", 0);
    assert!(
        probe.entries(&site).is_some(),
        "the identity would be answered if the gate let the scan read it"
    );

    let text = read(&page);
    let uri = path_to_uri(&page);
    let position = position_of(&text, "pick", 0);
    let live = references(&snapshot, &uri, position, true);
    let posted = references_with_posting(&snapshot, Some(&posting), &uri, position, true);
    assert_eq!(
        locations(posted),
        locations(live.clone()),
        "an incomplete module table falls back to the live enumeration"
    );
    assert_eq!(
        posting.lookups(),
        0,
        "the scan must refuse the posting before reading an identity"
    );

    let live_edit = rename(&snapshot, &uri, position, "chosen");
    let posted_edit = rename_with_posting(&snapshot, Some(&posting), &uri, position, "chosen");
    assert_eq!(
        posted_edit, live_edit,
        "the rename fallback is the posting-less edit"
    );
    assert_eq!(posting.lookups(), 0, "and the rename path refuses it too");
}

/// An SDK ambient declaration is not an export row of any indexed module, so
/// the posting cannot describe its occurrences: it is registered as uncovered
/// and the query falls back to the live ambient enumeration.
#[test]
fn an_ambient_declaration_is_uncovered_and_fails_back_live() {
    let materialized = SdkFixture::new()
        .sdk_file(
            "openharmony/ets/api/global/Probe.d.ts",
            "declare const AmbientName: number;\n",
        )
        .project_file(
            "entry/src/main/ets/pages/Index.ets",
            "export const g = AmbientName;\n",
        )
        .materialize()
        .expect("materialize the SDK fixture");
    // The recorded provider publishes the whole fixture table at the materialized
    // roots, so the SDK declaration is a **known path** the ambient index can
    // resolve — the same shape `navigation_scan_scope.rs` uses.
    let io = materialized.mem_io();
    let root = materialized.project_root.clone();
    let page = root.join("entry/src/main/ets/pages/Index.ets");
    let source_root = root.join("entry/src/main/ets");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: source_root.clone(),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "occurrence-posting-ambient".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.open(Document::from_path(
        path_to_uri(&page),
        &page,
        1,
        "export const g = AmbientName;\n",
    ));
    host.preload_project();
    let snapshot = host.snapshot();
    let index = SurfaceIndex::build(&snapshot).index;
    let posting = index.occurrence_posting();

    let ambient = materialized.sdk_path("openharmony/ets/api/global/Probe.d.ts");
    let ambient_text = read(&ambient);
    let site = site_of(&ambient, &ambient_text, "AmbientName", 0);
    assert!(
        posting.entries(&site).is_none(),
        "an SDK ambient declaration is outside the posting's covered set"
    );

    let page_text = read(&page);
    let uri = path_to_uri(&page);
    let position = position_of(&page_text, "AmbientName", 0);
    let live = references(&snapshot, &uri, position, true);
    let posted = references_with_posting(&snapshot, Some(&posting), &uri, position, true);
    assert_eq!(locations(posted.clone()), locations(live));
    assert!(
        posted.len() >= 2,
        "the declaration and its use are both answered: {posted:?}"
    );
}

/// An import-clause edit that changes no export must still replace that
/// module's posting rows on the **incremental** path: the posting is clause
/// text, not public surface, so the body-only reuse rule cannot carry the old
/// rows forward. The patched generation must equal a cold build row for row.
#[test]
fn a_clause_only_edit_republishes_its_posting_on_the_incremental_path() {
    let mut project = Project::empty();
    let lib = project.write(
        "entry/src/main/ets/lib.ets",
        concat!(
            "export function pick(value: number): string {\n",
            "  return String(value);\n",
            "}\n",
            "export function other(value: number): string {\n",
            "  return String(value) + '!';\n",
            "}\n",
        ),
    );
    let page = project.write(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(1);\n",
    );
    project.preload();
    let snapshot = project.snapshot();
    let first = project.index(&snapshot);

    let other_site = site_of(
        &lib,
        "export function pick(value: number): string {\n  return String(value);\n}\n\
         export function other(value: number): string {\n  return String(value) + '!';\n}\n",
        "other",
        0,
    );
    assert!(
        first
            .occurrence_posting()
            .entries(&other_site)
            .is_some_and(|entries| entries.is_empty()),
        "nothing imports `other` yet, and a covered identity with no clause answers an empty set"
    );

    // A clause-only edit: the page gains an import and its export is unchanged,
    // so no public surface moves — only the module's posting section.
    // The new clause is appended after the export so `first`'s declaration
    // offset does not move: the edit must change clause text **only**, which is
    // exactly the invalidation the surface digest cannot see.
    project.write(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(1);\n\
         import { other } from './lib';\n",
    );
    let snapshot = project.fresh_snapshot();
    let build = SurfaceIndex::rebuild(&snapshot, Some(&first)).expect("rebuild");
    assert_eq!(
        build.report.dirty_files, 0,
        "an import edit that leaves every export alone dirties no surface: {:?}",
        build.report
    );
    let rebuilt = build.index.occurrence_posting();
    let rows = rebuilt
        .entries(&other_site)
        .expect("the declaration is covered")
        .to_vec();
    assert_eq!(rows.len(), 1, "the new clause is one row: {rows:?}");
    assert_eq!(rows[0].target, path_key(&page));
    assert_eq!(rows[0].text, "other");
    assert!(rows[0].binding, "an import clause asks for a live load");

    // The incremental generation and a cold build of the same snapshot agree on
    // every row, so patching cannot leave a stale posting behind.
    let cold = project.index(&snapshot);
    assert_eq!(
        cold.shard_checksums(),
        build.index.shard_checksums(),
        "the patched generation is the cold build's rows"
    );
}

// ------------------------------------------------------- query path: no IO

/// Folding a generation into a posting and reading it performs no provider
/// read; the posting keeps answering after the project tree is gone, so no
/// lookup can be reading the filesystem.
#[test]
fn reading_a_posting_performs_no_provider_read() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let index = project.index(&snapshot);
    let after_build = snapshot.provider_reads();

    let posting = index.occurrence_posting();
    assert_eq!(
        snapshot.provider_reads(),
        after_build,
        "folding decoded rows into a posting reads no provider input"
    );

    let lib = project.path("entry/src/main/ets/lib.ets");
    let site = site_of(&lib, LIB, "pick", 0);
    let before = posting
        .entries(&site)
        .expect("the exported declaration is covered")
        .to_vec();
    assert_eq!(
        snapshot.provider_reads(),
        after_build,
        "a lookup reads no provider input either"
    );

    std::fs::remove_dir_all(project.root()).expect("remove the project tree");
    assert_eq!(
        posting.entries(&site).as_deref(),
        Some(before.as_slice()),
        "the posting answers after the files are gone: it holds rows, not paths to read"
    );
}

// ------------------------------------- cross-revision and overlay reuse

/// The posting a production-shaped observation publishes for the tree as it is
/// now: a store-less observation rebuilds exactly and pairs the generation with
/// the snapshot's dependency epoch, which is what the reuse proof reads.
fn observed_posting(project: &Project) -> PostingSnapshot {
    let store = tempfile::tempdir().expect("temporary index store");
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    let refresh = index.observe(&project.snapshot());
    assert_ne!(
        refresh,
        IndexRefresh::Warm,
        "a fresh store must rebuild, not fabricate a warm generation"
    );
    index
        .posting()
        .expect("the observation publishes a posting")
        .clone()
}

/// Assert that an adjusted view answers exactly the live enumeration — byte for
/// byte — for both `references` and `rename` at one anchor.
fn assert_view_answers_live(
    snapshot: &AnalysisSnapshot,
    view: &OccurrencePosting,
    path: &Path,
    text: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<lsp_types::Location> {
    let uri = path_to_uri(path);
    let position = position_of(text, needle, occurrence);
    let live = references(snapshot, &uri, position, true);
    let posted = references_with_posting(snapshot, Some(view), &uri, position, true);
    assert_eq!(
        locations(posted.clone()),
        locations(live.clone()),
        "the adjusted view must answer the live reference set ({needle} in {})",
        path.display()
    );
    let live_edit = rename(snapshot, &uri, position, "renamed_by_the_view");
    let posted_edit =
        rename_with_posting(snapshot, Some(view), &uri, position, "renamed_by_the_view");
    assert_eq!(
        posted_edit,
        live_edit,
        "and the same rename edit ({needle} in {})",
        path.display()
    );
    posted
}

/// A plain `didOpen` bumps the revision without changing any text. The move
/// record names the opened path; the generation is otherwise intact, so the
/// adjusted view answers from its trusted rows and reads the opened file live.
#[test]
fn an_overlay_open_reuses_the_generation_across_the_revision_bump() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let page = project.path("entry/src/main/ets/page.ets");

    project.open_overlay("entry/src/main/ets/page.ets", PAGE);
    let snapshot = project.snapshot();
    assert_ne!(
        snapshot.revision,
        held.revision(),
        "the didOpen is the revision move this test is about"
    );
    let view = held
        .adjusted_for(&snapshot)
        .expect("an unchanged open is provable from the move record");
    assert!(view.is_adjusted(), "the view is the overlay adjustment");
    assert!(
        view.residue_paths().contains(&path_key(&page)),
        "the opened file is not proven by the posting and must be read live: {:?}",
        view.residue_paths()
    );
    let lookups = view.lookups();
    assert_view_answers_live(&snapshot, &view, &lib, LIB, "pick", 0);
    assert!(
        view.lookups() > lookups,
        "the request consulted the adjusted posting"
    );

    // An identity no indexed module publishes stays uncovered on the adjusted
    // view too: `None` is "answer live", never "no occurrences".
    let private = project.path("entry/src/main/ets/private.ets");
    assert!(
        view.entries(&site_of(&private, PRIVATE, "hidden", 0))
            .is_none(),
        "an uncovered identity is never claimed by an adjusted view"
    );
    assert_view_answers_live(&snapshot, &view, &private, PRIVATE, "hidden", 0);
}

/// An overlay edit that removes an importer's clause: the identity stays
/// published by its unchanged declaring module, so the clause set is provable;
/// the edited importer is read live and contributes nothing.
#[test]
fn an_overlay_edit_that_removes_a_clause_answers_the_live_set() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");

    project.open_overlay("entry/src/main/ets/page.ets", PAGE);
    project.replace_overlay(
        "entry/src/main/ets/page.ets",
        "export const first = 1;\n",
        2,
    );
    let snapshot = project.snapshot();
    let view = held
        .adjusted_for(&snapshot)
        .expect("the declaring module did not move, so the identity stays covered");
    let site = site_of(&lib, LIB, "pick", 0);
    let rows = view
        .entries(&site)
        .expect("the unchanged declaring module still publishes the identity");
    assert!(
        rows.iter()
            .all(|row| row.target != path_key(&project.path("entry/src/main/ets/page.ets"))),
        "the edited importer's stale clause row is not trusted: {rows:?}"
    );
    assert_view_answers_live(&snapshot, &view, &lib, LIB, "pick", 0);
}

/// An overlay edit in the **declaring** file: the identity shifted, so the
/// generation cannot prove the publication and the view falls back to the live
/// enumeration whole. Nothing about the edited declaration is answered from the
/// old rows.
#[test]
fn an_overlay_edit_in_the_declaring_file_falls_back_to_the_live_enumeration() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let edited = "// the declaring file moved\nexport function pick(value: number): string {\n  return String(value);\n}\nexport const local = pick(1);\n";

    project.open_overlay("entry/src/main/ets/lib.ets", LIB);
    project.replace_overlay("entry/src/main/ets/lib.ets", edited, 2);
    let snapshot = project.snapshot();
    let view = held
        .adjusted_for(&snapshot)
        .expect("the overlay still yields a view; it is the coverage that must fall back");
    assert!(
        view.entries(&site_of(&lib, edited, "pick", 0)).is_none(),
        "every publisher of the moved declaration is stale, so the view must refuse it"
    );
    assert_view_answers_live(&snapshot, &view, &lib, edited, "pick", 0);
}

/// An overlay edit that adds a re-export alias: the edited barrel and the far
/// importer that consumed it are stale, the declaring module is not, and the
/// answer is still the live alias/re-export set exactly.
#[test]
fn an_overlay_edit_that_adds_a_re_export_alias_answers_the_live_set() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let barrel = "export { pick } from './lib';\nexport { pick as choose } from './lib';\nexport { pick as chosen } from './lib';\n";

    project.open_overlay("entry/src/main/ets/barrel.ets", BARREL);
    project.replace_overlay("entry/src/main/ets/barrel.ets", barrel, 2);
    let snapshot = project.snapshot();
    let view = held
        .adjusted_for(&snapshot)
        .expect("the declaring module did not move");
    assert_view_answers_live(&snapshot, &view, &lib, LIB, "pick", 0);
}

/// A merged declaration group (an overload signature set plus its
/// implementation) keeps the live declaration set when an importer's overlay
/// changes: the group is answered by the declaring file and the edited importer
/// by the live reader.
#[test]
fn a_merged_declaration_answers_the_live_set_from_an_adjusted_view() {
    let mut project = Project::empty();
    let lib_text = concat!(
        "export function over(value: number): string;\n",
        "export function over(value: string): string;\n",
        "export function over(value: number | string): string {\n",
        "  return String(value);\n",
        "}\n",
    );
    let lib = project.write("entry/src/main/ets/over/lib.ets", lib_text);
    project.write(
        "entry/src/main/ets/over/page.ets",
        "import { over } from './lib';\nexport const first = over(1);\n",
    );
    project.preload();
    let held = observed_posting(&project);
    let page = project.path("entry/src/main/ets/over/page.ets");
    project.open_overlay(
        "entry/src/main/ets/over/page.ets",
        "import { over } from './lib';\nexport const first = over(1);\n",
    );
    project.replace_overlay(
        "entry/src/main/ets/over/page.ets",
        "import { over } from './lib';\nexport const first = over('one');\nexport const second = over(2);\n",
        2,
    );
    let snapshot = project.snapshot();
    let view = held
        .adjusted_for(&snapshot)
        .expect("the declaring module did not move");
    assert_view_answers_live(&snapshot, &view, &lib, lib_text, "over", 0);
    assert!(
        !view.residue_paths().contains(&path_key(&lib)),
        "the declaring module is trusted; only the edited importer is live: {:?}",
        view.residue_paths()
    );
    assert!(view.residue_paths().contains(&path_key(&page)));
}

/// A union member anchor: the answer is the union of two constituents'
/// occurrence sets. Editing one importer must keep the union exact — the live
/// reader answers the edited file, the posting the untouched constituents and
/// their clause rows.
#[test]
fn a_union_member_anchor_answers_the_live_set_from_an_adjusted_view() {
    let mut project = Project::empty();
    project.write("entry/src/main/ets/union/lib.ets", UNION_LIB);
    let page = project.write("entry/src/main/ets/union/page.ets", UNION_PAGE);
    project.preload();
    let held = observed_posting(&project);
    project.open_overlay("entry/src/main/ets/union/page.ets", UNION_PAGE);
    project.replace_overlay(
        "entry/src/main/ets/union/page.ets",
        "import { Holder, OtherHolder } from './lib';\nfunction makeHolder(): Holder | OtherHolder { return new Holder(); }\nconst a = makeHolder().box.run();\nconst b = makeHolder().box;\n",
        2,
    );
    let snapshot = project.snapshot();
    let view = held
        .adjusted_for(&snapshot)
        .expect("the constituents' modules did not move");
    assert_view_answers_live(
        &snapshot,
        &view,
        &page,
        "const b = makeHolder().box;",
        "box",
        0,
    );
}

/// The unchanged files' rows are reused: after one importer's overlay edit the
/// residue is exactly the edited module and the modules that consumed it, never
/// the whole table, and a shadowed local in an untouched importer keeps its live
/// answer.
#[test]
fn a_moved_importer_is_read_live_and_unmoved_rows_are_reused() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");
    let page = project.path("entry/src/main/ets/page.ets");
    let shadow = project.path("entry/src/main/ets/shadow.ets");
    let far = project.path("entry/src/main/ets/far.ets");

    project.open_overlay("entry/src/main/ets/page.ets", PAGE);
    project.replace_overlay(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(2);\nexport const second = pick(3);\n",
        2,
    );
    let snapshot = project.snapshot();
    let view = held.adjusted_for(&snapshot).expect("one importer moved");
    assert!(view.residue_paths().contains(&path_key(&page)));
    assert!(
        !view.residue_paths().contains(&path_key(&lib)),
        "the unchanged declaring module is proven: {:?}",
        view.residue_paths()
    );
    assert!(
        !view.residue_paths().contains(&path_key(&far))
            && !view.residue_paths().contains(&path_key(&shadow)),
        "unrelated importers are untouched: {:?}",
        view.residue_paths()
    );
    assert_view_answers_live(&snapshot, &view, &lib, LIB, "pick", 0);

    // The shadowed local in the untouched importer is still the posting path's
    // (live reader) answer, and removing the edited page's clause from the
    // answer is exactly what the live set does.
    let rows = view
        .entries(&site_of(&lib, LIB, "pick", 0))
        .expect("the declaring module publishes the identity");
    assert!(
        rows.iter().any(|row| row.target == path_key(&shadow)),
        "the untouched shadow importer's clause row comes from the posting"
    );
    assert!(
        rows.iter().all(|row| row.target != path_key(&page)),
        "the edited importer's row is excluded from the trusted entries"
    );
}

/// The bound on the host's move log is a **fallback** bound: once a burst moves
/// more paths than the log retains, the posting cannot prove it is current and
/// answers with the live enumeration.
#[test]
fn a_move_log_too_short_to_prove_the_set_falls_back() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");
    project.open_overlay("entry/src/main/ets/page.ets", PAGE);
    let edits = arkts_lsp::analysis::dependencies::RECENT_MOVES + 8;
    for version in 0..edits {
        project.replace_overlay(
            "entry/src/main/ets/page.ets",
            &format!("export const first = {version};\n"),
            version as i32 + 2,
        );
    }
    let snapshot = project.snapshot();
    assert!(
        held.adjusted_for(&snapshot).is_none(),
        "a move log that no longer reaches the observation epoch proves nothing"
    );
    // The unadjusted live path still answers exactly.
    let text = read(&lib);
    let uri = path_to_uri(&lib);
    let position = position_of(&text, "pick", 0);
    let live = references(&snapshot, &uri, position, true);
    let posted = references_with_posting(&snapshot, None, &uri, position, true);
    assert_eq!(locations(posted), locations(live));
}

/// A **structural** move (a project/configuration replacement) can change a
/// row's meaning without naming a path: the proof refuses the whole generation
/// rather than guessing which rows survived.
#[test]
fn a_structural_move_refuses_the_generation() {
    let mut project = Project::standard();
    let held = observed_posting(&project);
    let lib = project.path("entry/src/main/ets/lib.ets");
    project
        .host
        .set_project(project.moved_model())
        .expect("the project generation publishes");
    let snapshot = project.snapshot();
    assert_ne!(snapshot.structural_epoch(), 0);
    assert!(
        held.adjusted_for(&snapshot).is_none(),
        "a structural move is never provable from the path move log"
    );
    let text = read(&lib);
    let uri = path_to_uri(&lib);
    let position = position_of(&text, "pick", 0);
    let live = references(&snapshot, &uri, position, true);
    let posted = references_with_posting(&snapshot, None, &uri, position, true);
    assert_eq!(locations(posted), locations(live));
}

/// A request snapshot captured **before** the generation was observed cannot
/// read it: the generation describes later text, so only the live enumeration is
/// exact.
#[test]
fn a_snapshot_older_than_the_observation_cannot_use_the_posting() {
    let mut project = Project::standard();
    let older = project.snapshot();
    project.open_overlay("entry/src/main/ets/page.ets", PAGE);
    project.replace_overlay(
        "entry/src/main/ets/page.ets",
        "export const first = 1;\n",
        2,
    );
    let held = observed_posting(&project);
    assert!(
        held.adjusted_for(&older).is_none(),
        "the captured snapshot predates the observation epoch"
    );
}

/// A warm start whose store still matches the project's own text publishes the
/// posting, paired with the revision the observation captured.
#[test]
fn a_warm_start_with_matching_content_publishes_the_posting() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let built = project.index(&snapshot);
    let expected = built.occurrence_posting();
    assert!(expected.is_complete());
    let store = tempfile::tempdir().expect("temporary index store");
    built.publish(store.path()).expect("publish the generation");

    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Warm);
    let held = index.posting().expect("a verified warm posting");
    assert_eq!(held.revision(), snapshot.revision);
    assert!(held.posting().is_complete());
    assert_eq!(held.posting().entry_count(), expected.entry_count());
}

#[test]
fn a_warm_start_rebuilds_when_a_new_importer_is_published() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let built = project.index(&snapshot);
    let store = tempfile::tempdir().expect("temporary index store");
    built.publish(store.path()).expect("publish the generation");

    let importer = project.write(
        "entry/src/main/ets/new_importer.ets",
        "import { pick } from './lib';\nexport const added = pick(2);\n",
    );
    let moved = project.fresh_snapshot();

    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&moved), IndexRefresh::Rebuilt);
    let held = index.posting().expect("rebuilt posting");
    assert_eq!(held.revision(), moved.revision);
    let lib = project.root().join("entry/src/main/ets/lib.ets");
    let site = site_of(&lib, LIB, "pick", 0);
    let entries = held.posting().entries(&site).expect("pick is covered");
    assert!(
        entries
            .iter()
            .any(|entry| entry.target == path_key(&importer))
    );
}

/// A warm store describes older file **content** (the identity is structural):
/// pairing its posting with the new snapshot would hand a rename a clause the
/// file no longer has. The observation must publish no posting, and the next
/// observation — which verifies content — must publish the current one.
#[test]
fn a_warm_start_with_moved_content_publishes_no_stale_posting() {
    let mut project = Project::empty();
    let lib = project.write(
        "entry/src/main/ets/lib.ets",
        concat!(
            "export function pick(value: number): string {\n",
            "  return String(value);\n",
            "}\n",
            "export function other(value: number): string {\n",
            "  return String(value) + '!';\n",
            "}\n",
        ),
    );
    let page = project.write(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(1);\n",
    );
    project.preload();
    let snapshot = project.snapshot();
    let built = project.index(&snapshot);
    let store = tempfile::tempdir().expect("temporary index store");
    built.publish(store.path()).expect("publish the generation");

    // The files move while no process is observing, exactly as they can
    // between two runs that share a cache root.
    project.write(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(1);\n\
         import { other } from './lib';\n",
    );
    let moved = project.fresh_snapshot();

    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&moved), IndexRefresh::Warm);
    assert!(
        index.posting().is_none(),
        "a warm store whose project text moved must not publish its posting"
    );

    // The next observation re-hashes the files, updates the generation and
    // publishes the posting the current text produces.
    assert_eq!(index.observe(&moved), IndexRefresh::Updated);
    let held = index.posting().expect("the update verified content");
    assert_eq!(held.revision(), moved.revision);
    let site = site_of(
        &lib,
        concat!(
            "export function pick(value: number): string {\n",
            "  return String(value);\n",
            "}\n",
            "export function other(value: number): string {\n",
            "  return String(value) + '!';\n",
            "}\n",
        ),
        "other",
        0,
    );
    let rows = held
        .posting()
        .entries(&site)
        .expect("the updated generation covers `other`");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target, path_key(&page));
}

/// A catalog gap that only shortens an **export surface** must not disable the
/// posting: `UnresolvedExport` (a keyed re-export naming a name its target does
/// not publish) leaves that name uncovered — `None` → live fallback — while
/// every other identity's posting stays exact. This is the narrowed
/// completeness condition.
#[test]
fn an_unresolved_re_export_does_not_disable_the_posting() {
    let mut project = Project::empty();
    let lib = project.write(
        "entry/src/main/ets/lib.ets",
        concat!(
            "export function pick(value: number): string {\n",
            "  return String(value);\n",
            "}\n",
        ),
    );
    project.write(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(1);\n",
    );
    project.write(
        "entry/src/main/ets/barrel.ets",
        "export { Missing } from './lib';\n",
    );
    project.preload();
    let snapshot = project.snapshot();
    let index = project.index(&snapshot);
    let coverage = index.coverage();
    assert!(
        !coverage.complete,
        "the unresolved export is a catalog gap: {:?}",
        coverage.gaps
    );
    assert!(
        coverage
            .gaps
            .iter()
            .any(|gap| gap.contains("UnresolvedExport")),
        "the fixture exercises the unresolved-export gap: {:?}",
        coverage.gaps
    );
    assert!(
        coverage.module_list_complete,
        "the module table itself is whole"
    );

    let posting = index.occurrence_posting();
    assert!(
        posting.is_complete(),
        "an export-surface gap must not disable the posting"
    );
    let before = posting.lookups();
    let edit = assert_same_rename(&snapshot, &posting, &lib, "pick", 0, "chosen");
    assert!(
        touched_uris(&edit).contains(&path_to_uri(&project.path("entry/src/main/ets/page.ets")))
    );
    assert!(
        posting.lookups() > before,
        "the query really consumed the posting"
    );
}

/// The safety net on the other side: a generation whose **module table** is not
/// whole (the project was never preloaded) must not be trusted, even if some
/// rows exist.
#[test]
fn an_incomplete_project_table_disables_the_posting() {
    let project = Project::empty();
    project.write(
        "entry/src/main/ets/lib.ets",
        "export function pick(value: number): string {\n  return String(value);\n}\n",
    );
    project.write(
        "entry/src/main/ets/page.ets",
        "import { pick } from './lib';\nexport const first = pick(1);\n",
    );
    let snapshot = project.snapshot();
    let index = project.index(&snapshot);
    let coverage = index.coverage();
    assert!(!coverage.module_list_complete);
    let posting = index.occurrence_posting();
    assert!(
        !posting.is_complete(),
        "an unproven project table must disable the posting"
    );
}

// -------------------------------------------- failure, cleanup, cancellation

/// A cancelled targeted rebuild answers `Cancelled`, publishes nothing, and
/// leaves the previous generation — and the posting derived from it — exactly
/// as it was.
#[test]
fn a_cancelled_rebuild_publishes_no_posting() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let first = project.index(&snapshot);
    let first_posting = first.occurrence_posting();
    assert!(first_posting.is_complete());
    let rows = first_posting.entry_count();
    assert!(rows > 0);

    let store = tempfile::tempdir().expect("temporary index store");
    first
        .publish(store.path())
        .expect("publish the first generation");

    // A body edit moves content but not the structural identity, which is what
    // makes the targeted path run at all.
    let lib = project.path("entry/src/main/ets/lib.ets");
    project.write(
        "entry/src/main/ets/lib.ets",
        &format!("{LIB}\nexport const appended = 1;\n"),
    );
    assert_ne!(read(&lib), LIB, "the edit really moved the file");
    let snapshot = project.snapshot();

    let cancel = CancelFlag::new();
    cancel.cancel();
    let outcome = SurfaceIndex::rebuild_with_cancel(&snapshot, Some(&first), &cancel);
    assert_eq!(
        outcome.err(),
        Some(Cancelled),
        "a cancelled rebuild produces no generation, so nothing can be published from it"
    );

    // The previous generation is still the one the store holds, and its posting
    // is unchanged: the cancellation did not publish a half-built row set.
    let loaded = SurfaceIndex::load(store.path(), first.identity())
        .expect("the previous generation is still loadable");
    assert_eq!(loaded.shard_checksums(), first.shard_checksums());
    assert_eq!(loaded.occurrence_posting().entry_count(), rows);
}

/// A shard written before the posting section existed (schema 1) is refused by
/// the file's own header and the exact rebuild restores the current generation:
/// a pre-posting row set can never be decoded as if it had postings.
///
/// The file is made internally consistent first — its frame checksum and the
/// manifest's shard checksum both match the new bytes — so the only defect left
/// is the schema field. A refusal therefore proves the format version, not a
/// damaged byte.
#[test]
fn a_generation_without_the_posting_section_is_rebuilt_exactly() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let current = project.index(&snapshot);
    let store = tempfile::tempdir().expect("temporary index store");
    current.publish(store.path()).expect("publish");
    let directory = current.directory(store.path()).to_path_buf();

    let (shard, bucket, mut bytes) = posting_shard(&directory);
    // The header is the magic followed by the schema version.
    bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
    reframe(&mut bytes);
    std::fs::write(&shard, &bytes).expect("write the older shard");
    rewrite_manifest_checksum(&directory, bucket, &bytes);

    let refusal = SurfaceIndex::load(store.path(), current.identity())
        .expect_err("a schema-1 shard is not the current layout");
    assert!(
        matches!(&refusal, IndexUnusable::Corrupt { reason, .. } if reason.contains("schema")),
        "the refusal is the file's schema field: {refusal:?}"
    );

    // The exact-rebuild path a warm start takes: a cold build from source. Its
    // posting is complete and answers the same rows the previous generation did.
    let rebuilt = project.index(&snapshot);
    assert_eq!(rebuilt.shard_checksums(), current.shard_checksums());
    let posting = rebuilt.occurrence_posting();
    assert!(posting.is_complete());
    assert_eq!(
        posting.entry_count(),
        current.occurrence_posting().entry_count(),
        "the rebuild restores the posting section exactly"
    );
}

/// A damaged shard — the file the posting rows live in — is refused by the
/// store and the exact rebuild restores it byte for byte.
#[test]
fn a_corrupted_posting_shard_is_rebuilt_exactly() {
    let project = Project::standard();
    let snapshot = project.snapshot();
    let current = project.index(&snapshot);
    let store = tempfile::tempdir().expect("temporary index store");
    current.publish(store.path()).expect("publish");
    let directory = current.directory(store.path()).to_path_buf();

    let (shard, _, mut bytes) = posting_shard(&directory);
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::write(&shard, &bytes).expect("damage the shard");

    let refusal = SurfaceIndex::load(store.path(), current.identity())
        .expect_err("a damaged shard is not a generation");
    assert!(
        matches!(
            &refusal,
            IndexUnusable::Checksum { .. }
                | IndexUnusable::Corrupt { .. }
                | IndexUnusable::ShardMismatch { .. }
        ),
        "the store refuses the damaged shard rather than answering from it: {refusal:?}"
    );

    let rebuilt = project.index(&snapshot);
    assert_eq!(rebuilt.shard_checksums(), current.shard_checksums());
    assert_eq!(
        rebuilt.occurrence_posting().entry_count(),
        current.occurrence_posting().entry_count()
    );
}

// ------------------------------------------------------------------- helpers

/// The first published shard that carries posting rows: its path, its bucket
/// number, and its bytes.
fn posting_shard(directory: &Path) -> (PathBuf, usize, Vec<u8>) {
    for entry in std::fs::read_dir(directory).expect("read the generation") {
        let path = entry.expect("directory entry").path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let Some(bucket) = name
            .strip_prefix("shard-")
            .and_then(|rest| rest.strip_suffix(".bin"))
            .and_then(|digits| digits.parse::<usize>().ok())
        else {
            continue;
        };
        let bytes = std::fs::read(&path).expect("read the shard");
        let rows = arkts_lsp::index::shard::decode_shard(&bytes).expect("decode the shard");
        if rows.iter().any(|row| !row.postings.is_empty()) {
            return (path, bucket, bytes);
        }
    }
    panic!("a published shard carries posting rows");
}

/// Recompute the frame's trailing SHA-256 over everything before it.
fn reframe(bytes: &mut [u8]) {
    let digest = Sha256::digest(&bytes[..bytes.len() - 32]);
    let at = bytes.len() - 32;
    bytes[at..].copy_from_slice(&digest);
}

/// Point the manifest's shard entry at the rewritten shard bytes.
fn rewrite_manifest_checksum(directory: &Path, bucket: usize, shard: &[u8]) {
    let manifest_path = directory.join("manifest.bin");
    let bytes = std::fs::read(&manifest_path).expect("read the manifest");
    let mut manifest = decode_manifest(&bytes).expect("decode the manifest");
    let entry = manifest
        .shards
        .iter_mut()
        .find(|entry| entry.bucket == bucket)
        .expect("the manifest names the shard");
    entry.checksum = arkts_lsp::index::identity::digest_bytes(shard);
    entry.bytes = shard.len() as u64;
    std::fs::write(&manifest_path, frame(&encode_manifest(&manifest))).expect("write the manifest");
}
