//! R2-RENAME-INDEX-FIRST.
//!
//! The rule: a rename whose edit set may reach a document outside the file table
//! is refused while the table cannot prove completeness — and **before** that
//! refusal the host makes one bounded attempt to complete the table. A session
//! that never preloaded (a single-file session, an editor that asked before the
//! project walk finished, a project whose first enumeration lost a path) then
//! answers the same set a fully preloaded session answers, instead of answering
//! nothing. When the attempt cannot prove the table (the budget cuts it short, a
//! path stays unreadable), the answer is exactly the refusal that state already
//! produced: `null` from `prepareRename`, `RequestFailed` from `rename`, never a
//! partial `WorkspaceEdit`.
//!
//! Three invariants carry the rule, and this file pins each one:
//!
//! * **the load is on the host, before the answer.** The request layer has the
//!   host prepare a snapshot and then computes the answer from it with the
//!   unchanged pure functions. The answering snapshot performs zero provider
//!   reads (`R1-NO-QUERY-IO`); the preparation's own reads belong to the attempt.
//! * **the bound is one budget and one attempt per state.** One attempt is one
//!   [`LoadBudget`]-bounded project load that seeds the declaring module first
//!   and then runs the project walk, both through one loader and one budget; a
//!   second request at a revision where an attempt already ran and did not prove
//!   the table reads nothing at all.
//! * **failure is the established refusal, never a partial edit.** A truncated
//!   load and a budget that refuses a read both leave the table incomplete; the
//!   answer is then exactly the refusal the same state already produced.
//!
//! The attempt is deliberately **not** made for every shape:
//!
//! * a symbol the decoder can prove in-file (a body-local binding, an unexported
//!   declaration, an aliased import's local alias) answers without any load;
//! * a shape refused in **every** table state — a member the declaring module
//!   publishes through a value of its owning type
//!   (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`) — is *not* the table's fault, so
//!   the gate declines the load and the refusal keeps the shape's own message.
//!   That family is an enumeration gap, not a completeness gap: this file
//!   asserts the shape's message **after** a successful preload.
//!
//! Coverage: success (a single-file session answers the preloaded set, byte for
//! byte, after one preparation, over the production filesystem provider and the
//! recording in-memory provider); boundary (the budget bound, one attempt per
//! state, the declined shapes, the prepared table's parse cache and workspace
//! index); failure (a truncated load answers exactly the refusal the same budget
//! applied by hand produces, and the answering snapshot produces no edit);
//! protocol (an in-memory connection drives the real server through
//! `initialize`/`didOpen`/`prepareRename`/`rename`, completing a table the
//! startup enumeration missed); position queries (the same one-attempt rule
//! serves `definition` and `hover`: a query on a listed-but-unreadable dependency
//! earns the table and answers, then repeated queries and a second capability
//! read nothing; under a refusing budget the query fails closed with zero
//! provider calls); cleanup (every attempt is one atomic host transaction, and a
//! fresh revision is a fresh attempt).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::{AnalysisHost, ProjectAnswerAttempt};
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::workspace_index::PathStatus;
use arkts_lsp::base_db::{DirCursor, DirPage, InputError, LoaderIo, MemLoaderIo};
use arkts_lsp::features::rename::{
    IncompleteProject, RenameError, index_first_path, prepare_rename, rename,
};
// The feature layer's request context, named apart from this file's own
// fixtures: the gate takes one over the *published* inputs, which is what
// `AnalysisHost::published_inputs_for` hands back.
use arkts_lsp::features::RequestContext as PublishedContext;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::{edits_for, text_edits, touched_uris};
use arkts_lsp_test_support::coords::{position_at, position_of, range_of};
use arkts_lsp_test_support::protocol::{
    definition_request, hover_request, notify, prepare_rename_request, receive_response,
    rename_request, request, send_did_open as did_open,
};
use lsp_server::Connection;

// ------------------------------------------------------------------ fixtures

/// The declaration file the anchors sit in: one exported function a closed
/// importer binds.
const LIB: &str = "export function pick(value: number) { return value; }\n";

/// The importer: written to disk, **never opened**.
const IMPORTER: &str = "import { pick } from '../lib';\nexport const first = pick(1);\n";

/// A third check target nobody imports: it makes the completeness arithmetic
/// non-trivial (an enumeration that saw two of three is visibly short).
const OTHER: &str = "export const untouched = 1;\n";

/// The canonical value-export shape (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`):
/// the member's owning type body is published only through a **value**, which
/// the occurrence enumeration cannot follow across files.
const VALUE_LIB: &str = "class Box {\n  run() {}\n}\nexport const box = new Box();\n";

/// Its importer, which reaches the member through the exported value.
const VALUE_PAGE: &str = "import { box } from '../lib';\nexport const u = box.run();\n";

/// A provably in-file symbol: no table is needed and no load may be attempted.
const LOCAL: &str = "function local(value: number) { return value; }\nconst used = local(1);\n";

/// The exported-local-alias shape: the alias itself is exported, so no table
/// state can prove the rename in-file and the gate declines it in every state.
const ALIAS_PAGE: &str = "import { pick as choose } from '../lib';\nexport { choose };\nexport const used = choose(1);\n";

/// The project both in-memory fixtures describe: one `entry` module whose
/// source root owns the three files above.
fn project_model(root: &Path) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: root.join("entry/src/main/ets"),
            language: LanguageKind::ArkTs,
            dependencies: std::collections::BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "rename-index-first".to_string(),
    })
}

/// A hermetic project over the recording in-memory provider: every read is
/// logged, so a pin can prove which reads the preparation made and that the
/// answer made none. The root path is fixed, so two sessions of this fixture
/// answer in the very same URIs and their workspace edits are comparable value
/// for value.
struct MemProject {
    io: Arc<MemLoaderIo>,
    lib: PathBuf,
    importer: PathBuf,
    lib_text: &'static str,
    importer_text: &'static str,
    host: AnalysisHost,
}

impl MemProject {
    fn new() -> MemProject {
        MemProject::with_budget_and_texts(LoadBudget::default(), LIB, IMPORTER)
    }

    fn with_budget(budget: LoadBudget) -> MemProject {
        MemProject::with_budget_and_texts(budget, LIB, IMPORTER)
    }

    fn with_texts(lib_text: &'static str, importer_text: &'static str) -> MemProject {
        MemProject::with_budget_and_texts(LoadBudget::default(), lib_text, importer_text)
    }

    fn with_budget_and_texts(
        budget: LoadBudget,
        lib_text: &'static str,
        importer_text: &'static str,
    ) -> MemProject {
        let root = PathBuf::from("/workspace/project");
        let source = root.join("entry/src/main/ets");
        let lib = source.join("lib.ets");
        let importer = source.join("pages/main.ets");
        let other = source.join("other.ets");
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(&lib, lib_text)
            .add_file(&importer, importer_text)
            .add_file(&other, OTHER);
        let host = AnalysisHost::with_loader_io(
            project_model(&root),
            Arc::new(SdkModel::empty()),
            io.clone(),
        )
        .with_load_budget(budget);
        MemProject {
            io,
            lib,
            importer,
            lib_text,
            importer_text,
            host,
        }
    }

    /// Open `lib.ets` as an overlay only: the buffer is the whole of what this
    /// session knows, so the table proves nothing.
    fn open_lib_overlay(&mut self) {
        self.host.open(Document::from_path(
            path_to_uri(&self.lib),
            &self.lib,
            1,
            self.lib_text,
        ));
    }

    /// Open the **importer** as an overlay, leaving the declaration closed: the
    /// import binding is unresolved until a load publishes the declaration, so
    /// the whole edit set hangs on the table.
    fn open_importer_overlay(&mut self) {
        self.host.open(Document::from_path(
            path_to_uri(&self.importer),
            &self.importer,
            1,
            self.importer_text,
        ));
    }

    fn lib_uri(&self) -> String {
        path_to_uri(&self.lib)
    }

    fn importer_uri(&self) -> String {
        path_to_uri(&self.importer)
    }
}

/// The same project behind the production filesystem provider: real files in a
/// temporary directory, so the behavior is pinned on the provider the server
/// installs and not only on the hermetic one.
struct FsProject {
    _temp: tempfile::TempDir,
    lib: PathBuf,
    importer: PathBuf,
    host: AnalysisHost,
}

impl FsProject {
    fn new() -> FsProject {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let source = root.join("entry/src/main/ets");
        std::fs::create_dir_all(source.join("pages")).expect("source root");
        let lib = source.join("lib.ets");
        let importer = source.join("pages/main.ets");
        let other = source.join("other.ets");
        std::fs::write(&lib, LIB).expect("lib");
        std::fs::write(&importer, IMPORTER).expect("importer");
        std::fs::write(&other, OTHER).expect("other");
        let host = AnalysisHost::new(project_model(&root), Arc::new(SdkModel::empty()));
        FsProject {
            _temp: temp,
            lib,
            importer,
            host,
        }
    }

    fn open_lib_overlay(&mut self) {
        self.host.open(Document::from_path(
            path_to_uri(&self.lib),
            &self.lib,
            1,
            LIB,
        ));
    }

    fn lib_uri(&self) -> String {
        path_to_uri(&self.lib)
    }

    fn importer_uri(&self) -> String {
        path_to_uri(&self.importer)
    }
}

// ------------------------------------------------------------------- helpers

// The coordinate helpers (`offset_of`, `position_of`, `range_of`), the answer
// extractors (`edits_for`, `touched_uris`, `text_edits`) and the protocol
// builders (`request`, `notify`, `receive_response`, `did_open`,
// `prepare_rename_request`, `rename_request`) are the shared harness's; see the
// imports at the top of this file.

/// The rename answer, unwrapped: the edit for a successful rename.
fn renamed_edit(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> lsp_types::WorkspaceEdit {
    rename(snapshot, uri, position, new_name)
        .expect("the rename is not refused")
        .expect("the rename resolves")
}

/// The refusal message of a rename the policy must reject.
fn refusal(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
    new_name: &str,
) -> String {
    match rename(snapshot, uri, position, new_name) {
        Err(RenameError::IncompleteProject(IncompleteProject(message))) => message,
        other => panic!("expected an incomplete-project refusal, got {other:?}"),
    }
}

/// The implementation's own table message for `snapshot`: the test never spells
/// the counts, so text and signal can never drift apart.
fn expected_refusal(snapshot: &AnalysisSnapshot, name: &str) -> String {
    let completeness = snapshot.input_completeness();
    let mut cause = String::new();
    if completeness.truncated {
        cause.push_str(", the load was truncated");
    }
    if completeness.failures > 0 {
        cause.push_str(&format!(
            ", {} path(s) could not be read",
            completeness.failures
        ));
    }
    format!(
        "cannot rename '{name}': the project file table is incomplete ({} of {} check targets loaded{cause}), so an importer in a file outside it cannot be proven to be included in the edit; rename is limited to symbols that cannot cross files until the project is preloaded",
        completeness.loaded, completeness.targets
    )
}

/// The implementation's message for the **value-export** refusal
/// (`R0-MEMBER-VALUE-EXPORT-REACHABILITY`): the shape's own reason, spelled out
/// here in full so the pin asserts the contract's text and not a call into the
/// implementation that would agree with itself.
fn value_export_refusal(member: &str, exported: &str) -> String {
    format!(
        "cannot rename '{member}': the declaring module exports '{exported}', which gives an importer a way to reach the type body that declares this member without naming it, so a file outside the snapshot cannot be proven to be included in the edit; member rename is limited to members no exported value of the owning type can reach"
    )
}

/// Two workspace edits asserted equal file by file: `changes` is a `HashMap`,
/// so the comparison is per URI and per span, never by map iteration.
fn assert_same_workspace_edit(left: &lsp_types::WorkspaceEdit, right: &lsp_types::WorkspaceEdit) {
    let uris = touched_uris(left);
    assert_eq!(uris, touched_uris(right));
    for uri in uris {
        assert_eq!(
            edits_for(left, &uri),
            edits_for(right, &uri),
            "edits for {uri}"
        );
    }
}

/// The rename answer for the `entry` fixture's exported `pick`, asserted shape
/// by shape: the declaration in `lib.ets`, the specifier and the call in the
/// closed importer.
fn assert_pick_answer(edit: &lsp_types::WorkspaceEdit, lib_uri: &str, importer_uri: &str) {
    let mut expected = vec![lib_uri.to_string(), importer_uri.to_string()];
    expected.sort();
    assert_eq!(touched_uris(edit), expected);
    assert_eq!(
        edits_for(edit, lib_uri),
        text_edits(LIB, "pick", &[0], "choose"),
        "the declaration is rewritten"
    );
    assert_eq!(
        edits_for(edit, importer_uri),
        text_edits(IMPORTER, "pick", &[0, 1], "choose"),
        "the closed importer's binding and use are rewritten through the table"
    );
}

/// The `prepareRename` answer the completed table must give the `pick`
/// declaration: the caret range and the placeholder the edits rewrite.
fn pick_prepare_response() -> lsp_types::PrepareRenameResponse {
    lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
        range: range_of(LIB, "pick", 0),
        placeholder: "pick".to_string(),
    }
}

// ------------------------------------------- the host entry: the prepared set

/// The headline, on the **production** provider: a session that never preloaded
/// refuses the shape a preloaded session answers, and one bounded preparation
/// before the answer makes it answer the same set.
#[test]
fn a_single_file_session_answers_the_preloaded_set_after_one_preparation() {
    // The reference session: the same project, explicitly preloaded.
    let mut preloaded = FsProject::new();
    preloaded.open_lib_overlay();
    preloaded.host.preload_project();
    assert!(
        preloaded.host.project_inputs_complete(),
        "the fixture preload must publish a complete table: {:?}",
        preloaded.host.input_completeness()
    );
    let uri = preloaded.lib_uri();
    let position = position_of(LIB, "pick", 0);
    let expected = renamed_edit(&preloaded.host.snapshot(), &uri, position, "choose");
    assert_pick_answer(&expected, &uri, &preloaded.importer_uri());

    // The single-file session: the overlay is the whole of what it knows, so
    // the rename that may cross files is refused and not advertised.
    let mut single = FsProject::new();
    single.open_lib_overlay();
    let single_uri = single.lib_uri();
    let single_importer_uri = single.importer_uri();
    let before = single.host.snapshot();
    let published = single.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert!(
        !before.project_inputs_complete(),
        "an overlay-only session has made no completeness claim"
    );
    assert_eq!(
        index_first_path(&before, &context, &single_uri, position),
        Some(single.lib.clone()),
        "the gate names the declaring file whose root the load must include"
    );
    assert_eq!(prepare_rename(&before, &single_uri, position), None);
    assert_eq!(
        refusal(&before, &single_uri, position, "choose"),
        expected_refusal(&before, "pick")
    );

    // The index-first request: one bounded preparation, then the pure answer.
    let prepared = single.host.prepare_project_answer(&single.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert!(single.host.project_inputs_complete());
    let after = single.host.snapshot();
    assert!(
        after.project_inputs_complete(),
        "the preparation publishes the same claim a preload does: {:?}",
        after.input_completeness()
    );
    assert_eq!(
        prepare_rename(&after, &single_uri, position),
        Some(pick_prepare_response())
    );
    let answer = renamed_edit(&after, &single_uri, position, "choose");
    assert_pick_answer(&answer, &single_uri, &single_importer_uri);
    // The two sessions live in different temp directories, so their URIs
    // differ; the answer is the same set because both match the canonical
    // edits for the identical source text.
    assert_eq!(
        edits_for(&answer, &single_uri),
        edits_for(&expected, &uri),
        "the declaring file's edits are the preloaded session's"
    );
    assert_eq!(
        edits_for(&answer, &single_importer_uri),
        edits_for(&expected, &preloaded.importer_uri()),
        "the closed importer's edits are the preloaded session's"
    );
}

/// The recording provider, with the accounting the production provider cannot
/// give: the preparation's reads are the attempt's own, the answering snapshot
/// reads nothing, and the prepared table is the ordinary table the parse cache
/// and the workspace index already know.
#[test]
fn the_preparation_reads_on_the_host_and_the_answering_snapshot_reads_nothing() {
    // The reference session, explicitly preloaded.
    let mut preloaded = MemProject::new();
    preloaded.open_lib_overlay();
    preloaded.host.preload_project();
    assert!(preloaded.host.project_inputs_complete());
    let uri = preloaded.lib_uri();
    let importer_uri = preloaded.importer_uri();
    let position = position_of(LIB, "pick", 0);
    let expected = renamed_edit(&preloaded.host.snapshot(), &uri, position, "choose");

    // The single-file session: overlay only, nothing read.
    let mut single = MemProject::new();
    single.open_lib_overlay();
    assert_eq!(
        single.io.read_count(),
        0,
        "an overlay-only session has read nothing"
    );
    let before = single.host.snapshot();
    assert!(!before.project_inputs_complete());
    assert_eq!(prepare_rename(&before, &uri, position), None);

    // One bounded preparation on the host, then the pure answer from the
    // snapshot it published.
    let prepared = single.host.prepare_project_answer(&single.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert!(single.host.project_inputs_complete());
    // The attempt's read evidence, measured rather than self-reported: the
    // recording provider logs every call the attempt made, and the host's
    // completeness claim counts the targets the enumeration found.
    let reads = single.io.read_count();
    assert!(
        reads >= 2,
        "the preparation read the project through the provider: {:?}",
        single.io.text_reads()
    );
    assert_eq!(
        single.host.input_completeness().targets,
        3,
        "the enumeration found the declaration, the importer and the third target"
    );

    let snapshot = single.host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preparation is not a query read"
    );
    let answer = renamed_edit(&snapshot, &uri, position, "choose");
    assert_pick_answer(&answer, &uri, &importer_uri);
    assert_same_workspace_edit(&answer, &expected);
    assert_eq!(
        prepare_rename(&snapshot, &uri, position),
        Some(pick_prepare_response())
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "R1-NO-QUERY-IO: the answering snapshot reads nothing"
    );
    assert_eq!(
        single.io.read_count(),
        reads,
        "and the provider saw no query-time read"
    );

    // The prepared table is the table the rest of the layer already knows: the
    // host's one cross-request parse cache served the question's parses, and the
    // workspace index of the published revision folds in the same claim and
    // holds the reverse edge the rename rewrote.
    let cache = single.host.parse_cache();
    assert!(
        cache.holds_path(&single.importer),
        "the closed importer's parse is resident in the host's cache"
    );
    assert!(
        cache.holds_path(&single.lib),
        "the open overlay's parse is resident too (the protected tier)"
    );
    let index = single.host.workspace_index();
    assert!(
        index.coverage().complete,
        "the index folds in the prepared claim: {:?}",
        index.coverage()
    );
    assert_eq!(
        index.importers_of(&single.lib),
        vec![single.importer.clone()],
        "the reverse edge the rename rewrote is in the index"
    );
    assert_eq!(index.status_of(&single.importer), PathStatus::Indexed);
}

/// The "file was never loaded" half of the task: the importer is open and the
/// declaration it binds is a **closed** file the session never loaded. The
/// binding is unresolved before the preparation, so the whole edit set hangs on
/// the table — and the answer must still come entirely from published inputs: a
/// query that reached the provider for the declaration would show up in
/// `provider_reads` (`R1-NO-QUERY-IO`).
#[test]
fn a_never_loaded_declaration_answers_without_a_query_read() {
    let mut page = MemProject::new();
    page.open_importer_overlay();
    let position = position_of(IMPORTER, "pick", 0);
    let before = page.host.snapshot();
    let published = page.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert!(!before.project_inputs_complete());
    assert_eq!(
        index_first_path(&before, &context, &page.importer_uri(), position),
        Some(page.importer.clone()),
        "the unresolved binding needs the declaration loaded"
    );
    let prepared = page.host.prepare_project_answer(&page.importer);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert!(page.host.project_inputs_complete());
    let snapshot = page.host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preparation is not a query read"
    );
    let reads = page.io.read_count();
    let answer = renamed_edit(&snapshot, &page.importer_uri(), position, "choose");
    assert_pick_answer(&answer, &page.lib_uri(), &page.importer_uri());
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "R1-NO-QUERY-IO: resolving the never-loaded declaration reads nothing"
    );
    assert_eq!(
        page.io.read_count(),
        reads,
        "and the provider log does not move while the answer resolves the declaration"
    );
}

/// Determinism: two sessions over the same fixture, run through the same
/// sequence, publish the same claim, the same provider traffic and the same
/// edits; and one snapshot answers the same twice.
#[test]
fn the_preparation_is_deterministic() {
    let session = |()| {
        let mut project = MemProject::new();
        project.open_lib_overlay();
        let uri = project.lib_uri();
        let position = position_of(LIB, "pick", 0);
        let prepared = project.host.prepare_project_answer(&project.lib);
        assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
        let snapshot = project.host.snapshot();
        let edit = renamed_edit(&snapshot, &uri, position, "choose");
        let second = renamed_edit(&snapshot, &uri, position, "choose");
        assert_same_workspace_edit(&edit, &second);
        (
            // The attempt's fingerprint: the completeness claim the host
            // recorded (`targets`, `truncated` and `failures`) and the traffic
            // the recording provider logged.
            project.host.input_completeness(),
            (
                project.io.text_reads().len(),
                project.io.dir_reads().len(),
                project.io.read_count(),
            ),
            touched_uris(&edit),
            edits_for(&edit, &uri),
            edits_for(&edit, &project.importer_uri()),
        )
    };
    let first = session(());
    let second = session(());
    assert_eq!(first, second, "two identical sessions answer identically");
    assert!(!first.0.truncated, "the fixture load is not truncated");
}

// --------------------------------------------- the bound: budget and retries

/// A budget that refuses the closure walk: the preparation cannot prove the
/// table, so the answer is the refusal the *same budget applied by hand*
/// produces — and the attempt is made once per state, not once per request.
#[test]
fn a_truncated_budget_refuses_like_the_same_budget_applied_by_hand() {
    let budget = LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    };
    // The state an explicit preload under this budget publishes: the reference
    // for "exactly today's refusal".
    let mut by_hand = MemProject::with_budget(budget);
    by_hand.open_lib_overlay();
    let uri = by_hand.lib_uri();
    let position = position_of(LIB, "pick", 0);
    by_hand.host.preload_project();
    let incomplete = by_hand.host.snapshot();
    assert!(!incomplete.project_inputs_complete());
    assert!(incomplete.input_completeness().truncated);
    let expected = refusal(&incomplete, &uri, position, "choose");
    assert_eq!(expected, expected_refusal(&incomplete, "pick"));
    assert!(
        expected.contains("the load was truncated"),
        "the message names the truncated load: {expected}"
    );

    // The request path: the same budget, applied by the preparation.
    let mut project = MemProject::with_budget(budget);
    project.open_lib_overlay();
    let prepared = project.host.prepare_project_answer(&project.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert!(!project.host.project_inputs_complete());
    let snapshot = project.host.snapshot();
    assert_eq!(
        snapshot.input_completeness(),
        incomplete.input_completeness(),
        "the preparation records the claim an explicit preload records"
    );
    assert_eq!(prepare_rename(&snapshot, &uri, position), None);
    assert_eq!(
        refusal(&snapshot, &uri, position, "choose"),
        expected,
        "a truncated preload answers exactly the refusal the same budget gives by hand"
    );

    // One attempt per state: the second request reads nothing.
    let reads = project.io.read_count();
    let second = project.host.prepare_project_answer(&project.lib);
    assert_eq!(second, ProjectAnswerAttempt::AlreadyAttempted);
    assert_eq!(
        project.io.read_count(),
        reads,
        "the project is walked once per state, not once per request"
    );
    assert_eq!(
        project.host.snapshot().input_completeness(),
        incomplete.input_completeness()
    );
}

/// The gate's published-input view is cached **per revision**, and a table that
/// already proves itself is never asked for one (`R2-RENAME-INDEX-FIRST`,
/// `R2-REQUEST-CONTEXT`).
///
/// Building the view is a deep copy of the whole published input table plus a
/// fresh `Vfs` and source-root registry, and the request layer opens it on every
/// `prepareRename`/`rename` — a request the editor sends as the caret moves.
/// The host's per-revision cell ([`AnalysisHost::published_inputs_for`]) is what
/// makes the copy once per revision rather than once per request, and
/// [`AnalysisHost::published_inputs_builds`] is the counter that proves it. The
/// counter is measurement state, which is why this pin reads it rather than a
/// timing.
#[test]
fn the_published_view_is_built_once_per_revision_and_never_for_a_complete_table() {
    let mut project = MemProject::with_texts(VALUE_LIB, VALUE_PAGE);
    project.open_lib_overlay();
    let uri = project.lib_uri();
    let position = position_of(VALUE_LIB, "run", 0);
    let before = project.host.snapshot();
    assert!(
        !before.project_inputs_complete(),
        "the fixture must not start complete, or the gate would need no view"
    );
    assert_eq!(
        project.host.published_inputs_builds(),
        0,
        "asking for a snapshot builds no view"
    );

    // Three gate calls at one revision: one build, and the same three answers
    // the pre-cache gate gave.
    for _ in 0..3 {
        let published = project.host.published_inputs_for(&before);
        let context = PublishedContext::new(&published);
        assert_eq!(
            index_first_path(&before, &context, &uri, position),
            None,
            "the value-export shape is declined in every table state"
        );
    }
    assert_eq!(
        project.host.published_inputs_builds(),
        1,
        "one revision, one published-view build"
    );

    // A revision move rebuilds, and a snapshot from the older revision is
    // served by its *own* key rather than the newer view's: the cache is keyed
    // on the snapshot's revision, so a stale caller cannot be answered from a
    // view built for a newer state.
    project.open_importer_overlay();
    let after = project.host.snapshot();
    assert_ne!(
        after.revision, before.revision,
        "the edit moved the revision"
    );
    let rebuilt = project.host.published_inputs_for(&after);
    assert_eq!(
        project.host.published_inputs_builds(),
        2,
        "a new revision needs its own view"
    );
    assert_eq!(
        project.host.published_inputs_for(&before).revision,
        before.revision,
        "the older snapshot is answered from a view of its own revision"
    );
    assert_eq!(
        project.host.published_inputs_builds(),
        3,
        "and building it is a third build, not the new revision's view"
    );
    assert_eq!(rebuilt.revision, after.revision);

    // A complete table: the request layer asks the gate's own predicate before
    // it asks for a view, so no view is built at all.
    //
    // The two steps below are the handler's own ordering
    // (`server/dispatch.rs`, `PooledPrepared::handle`) reproduced here, because
    // the counter lives on a host the spawned server owns and no request-level
    // test can reach it. What that pins is the *predicate's agreement with the
    // gate*: were `index_first_is_warranted` to answer `true` for a table that
    // proves itself, the build would happen and the counter would read 1. The
    // incomplete case below is the other direction, so the claim is two-sided
    // rather than vacuous.
    let gate_steps = |project: &MemProject, snapshot: &AnalysisSnapshot| {
        if arkts_lsp::features::rename::index_first_is_warranted(snapshot) {
            let published = project.host.published_inputs_for(snapshot);
            let context = PublishedContext::new(&published);
            index_first_path(
                snapshot,
                &context,
                &project.lib_uri(),
                position_of(LIB, "pick", 0),
            )
        } else {
            None
        }
    };

    let mut complete = MemProject::with_texts(VALUE_LIB, VALUE_PAGE);
    complete.open_lib_overlay();
    complete.host.preload_project();
    let settled = complete.host.snapshot();
    assert!(
        settled.project_inputs_complete(),
        "the preload completed it"
    );
    assert_eq!(
        gate_steps(&complete, &settled),
        None,
        "a complete table decides nothing, so the gate is not asked"
    );
    assert_eq!(
        complete.host.published_inputs_builds(),
        0,
        "a complete table is never asked for a published-input view"
    );

    // The same two steps on a table that does *not* prove itself do build one.
    let mut partial = MemProject::with_texts(VALUE_LIB, VALUE_PAGE);
    partial.open_lib_overlay();
    let open = partial.host.snapshot();
    assert!(!open.project_inputs_complete());
    assert_eq!(gate_steps(&partial, &open), None, "the value-export shape");
    assert_eq!(
        partial.host.published_inputs_builds(),
        1,
        "an incomplete table is asked for one, so the assertion above is not vacuous"
    );
}

/// The gate: a shape no complete table can answer is refused **without** a
/// load, and stays refused after a successful preload — the refusal is the
/// shape's, not the table's.
#[test]
fn the_gate_declines_shapes_a_complete_table_cannot_answer() {
    // The value-export shape from `R0-MEMBER-VALUE-EXPORT-REACHABILITY`.
    let mut value = MemProject::with_texts(VALUE_LIB, VALUE_PAGE);
    value.open_lib_overlay();
    let uri = value.lib_uri();
    let position = position_of(VALUE_LIB, "run", 0);
    let before = value.host.snapshot();
    let published = value.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert_eq!(
        index_first_path(&before, &context, &uri, position),
        None,
        "the table is not this shape's obstacle, so no load is warranted"
    );
    assert_eq!(value.io.read_count(), 0, "no load was attempted");
    assert_eq!(
        refusal(&before, &uri, position, "renamed"),
        value_export_refusal("run", "box")
    );
    assert_eq!(prepare_rename(&before, &uri, position), None);

    // The same shape on a complete table: the refusal does not move.
    value.host.preload_project();
    assert!(value.host.project_inputs_complete());
    let complete = value.host.snapshot();
    assert_eq!(
        refusal(&complete, &uri, position, "renamed"),
        value_export_refusal("run", "box"),
        "the index does not fix an enumeration gap, and this pin says so"
    );
    assert_eq!(prepare_rename(&complete, &uri, position), None);

    // A provably in-file symbol: no table needed, no load warranted, and the
    // local degradation answers as before.
    let mut local = MemProject::with_texts(LOCAL, IMPORTER);
    local.open_lib_overlay();
    let uri = local.lib_uri();
    let position = position_of(LOCAL, "local", 0);
    let before = local.host.snapshot();
    let published = local.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert_eq!(index_first_path(&before, &context, &uri, position), None);
    assert_eq!(local.io.read_count(), 0);
    let edit = renamed_edit(&before, &uri, position, "renamed");
    assert_eq!(
        edits_for(&edit, &uri),
        text_edits(LOCAL, "local", &[0, 1], "renamed")
    );
}

// --------------------------------------------------------------- the protocol

/// A project on disk for the real server path: a manifest-discoverable
/// HarmonyOS module (the `r1_server_preload.rs` fixture shape).
struct ServerFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    lib: PathBuf,
    importer: PathBuf,
    /// A third source file whose *first* read fails: the startup enumeration
    /// misses it, so the session opens with an unproven table.
    broken: PathBuf,
    disk: Arc<MemLoaderIo>,
}

fn server_fixture() -> ServerFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n",
    )
    .expect("module manifest");
    let lib = ets.join("lib.ets");
    let importer = ets.join("pages/main.ets");
    let broken = ets.join("broken.ets");
    std::fs::write(&lib, LIB).expect("lib");
    std::fs::write(&importer, IMPORTER).expect("importer");
    std::fs::write(&broken, OTHER).expect("broken");
    let disk = Arc::new(MemLoaderIo::new());
    disk.add_file(&lib, LIB)
        .add_file(&importer, IMPORTER)
        .add_file(&broken, OTHER);
    ServerFixture {
        _temp: temp,
        root,
        lib,
        importer,
        broken,
        disk,
    }
}

/// The fixture provider: the production-shaped in-memory disk, with a set of
/// paths whose *first* read fails. The startup preload loses them; the request
/// that follows finds them readable, which is the state index-first exists for.
#[derive(Debug)]
struct FlakyDisk {
    disk: Arc<MemLoaderIo>,
    fail_once: Mutex<Vec<PathBuf>>,
}

impl FlakyDisk {
    fn new(disk: Arc<MemLoaderIo>) -> FlakyDisk {
        FlakyDisk {
            disk,
            fail_once: Mutex::new(Vec::new()),
        }
    }

    fn fail_once(&self, path: impl Into<PathBuf>) -> &FlakyDisk {
        self.fail_once
            .lock()
            .expect("flaky queue")
            .push(path.into());
        self
    }
}

impl LoaderIo for FlakyDisk {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        let mut queue = self.fail_once.lock().expect("flaky queue");
        if let Some(index) = queue.iter().position(|path| path == file) {
            queue.remove(index);
            return Err(InputError::unreadable(file, "a transient read failure"));
        }
        drop(queue);
        self.disk.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.disk.read_dir_page(dir, limit, after)
    }
}

// divergence: the fixture owns the project layout (root/sdk/cache), so this
// adapter builds the `ServerConfig` the shared `spawn_server*` take; the two
// variants below also expose the message-loop thread id the read-accounting
// pins need, which a shared spawner cannot.
fn spawn_server(
    fixture: &ServerFixture,
    io: Arc<dyn LoaderIo>,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    spawn_server_with_budget(fixture, io, LoadBudget::default())
}

fn spawn_server_with_budget(
    fixture: &ServerFixture,
    io: Arc<dyn LoaderIo>,
    budget: LoadBudget,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let (client, handle, _) = spawn_server_on_the_message_loop(fixture, io, budget);
    (client, handle)
}

/// What [`spawn_server_on_the_message_loop`] hands back: the client side of the
/// in-memory connection, the thread running the server, and the id that thread
/// records for itself.
///
/// Named rather than written out in the signature so the return type stays
/// legible (`clippy::type_complexity`), and so the three handles are described
/// once for the pins that destructure them.
type MessageLoopServer = (
    Connection,
    JoinHandle<anyhow::Result<()>>,
    Arc<Mutex<Option<std::thread::ThreadId>>>,
);

/// [`spawn_server_with_budget`], also handing back the id of the thread that
/// runs the connection — the message loop the request gate runs on — so a pin
/// can separate that thread's reads from the worker pool's.
fn spawn_server_on_the_message_loop(
    fixture: &ServerFixture,
    io: Arc<dyn LoaderIo>,
    budget: LoadBudget,
) -> MessageLoopServer {
    let config = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    )
    .with_load_budget(budget);
    let (server, client) = Connection::memory();
    let message_loop: Arc<Mutex<Option<std::thread::ThreadId>>> = Arc::new(Mutex::new(None));
    let recorded = message_loop.clone();
    let handle = std::thread::spawn(move || {
        *recorded.lock().expect("message-loop id") = Some(std::thread::current().id());
        arkts_lsp::server::run_connection_with_io(server, config, io)
    });
    (client, handle, message_loop)
}

/// The fixture provider with the request-level accounting the gate pin needs:
/// every text and directory read the production provider performs is counted
/// against the thread that performed it, so the message loop's reads can be
/// told apart from the worker pool's.
#[derive(Debug)]
struct CountingDisk {
    disk: Arc<MemLoaderIo>,
    by_thread: Mutex<std::collections::HashMap<std::thread::ThreadId, usize>>,
}

impl CountingDisk {
    fn new(disk: Arc<MemLoaderIo>) -> CountingDisk {
        CountingDisk {
            disk,
            by_thread: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// How many provider calls `thread` has performed.
    fn calls_on(&self, thread: std::thread::ThreadId) -> usize {
        self.by_thread
            .lock()
            .expect("read ledger")
            .get(&thread)
            .copied()
            .unwrap_or(0)
    }

    /// How many provider calls every thread has performed, in total.
    fn total_calls(&self) -> usize {
        self.by_thread.lock().expect("read ledger").values().sum()
    }

    fn record(&self) {
        *self
            .by_thread
            .lock()
            .expect("read ledger")
            .entry(std::thread::current().id())
            .or_insert(0) += 1;
    }
}

impl LoaderIo for CountingDisk {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.record();
        self.disk.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.record();
        self.disk.read_dir_page(dir, limit, after)
    }
}

fn initialize(connection: &Connection, workspace: &Path) {
    connection
        .sender
        .send(request(
            1,
            "initialize",
            lsp_types::InitializeParams {
                process_id: None,
                capabilities: lsp_types::ClientCapabilities::default(),
                workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                    uri: path_to_uri(workspace).parse().expect("uri"),
                    name: "rename-index-first".to_string(),
                }]),
                ..lsp_types::InitializeParams::default()
            },
        ))
        .unwrap();
    receive_response(connection, 1);
    connection
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .unwrap();
}

fn shutdown(connection: &Connection) {
    connection
        .sender
        .send(request(99, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(connection, 99);
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
}

/// Deterministic synchronisation after a `didOpen` **notification**: the state
/// owner processes messages in order, so a request answered afterwards proves
/// the open was applied.
///
/// A `textDocument/diagnostic` is the sync message because it is a pure
/// snapshot query — it neither reads the provider nor publishes an input, and
/// it does not run the rename gate — so it cannot hollow the provider-call
/// measurements below. A `thread::sleep` is banned by the repository rules and
/// is not a synchronisation primitive.
fn settle_after_open(connection: &Connection, path: &Path) {
    connection
        .sender
        .send(request(
            100,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: path_to_uri(path).parse().expect("uri"),
                },
                identifier: None,
                previous_result_id: None,
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    receive_response(connection, 100);
}

/// The protocol headline: the server opens with an unproven table (the startup
/// enumeration could not read one target), and the first rename completes it on
/// the request thread and answers the whole set — `prepareRename` and `rename`
/// agreeing.
#[test]
fn the_server_completes_the_table_a_rename_request_needs() {
    let fixture = server_fixture();
    let disk = FlakyDisk::new(fixture.disk.clone());
    disk.fail_once(&fixture.broken);
    let server_io: Arc<dyn LoaderIo> = Arc::new(disk);
    let (client, handle) = spawn_server(&fixture, server_io);
    initialize(&client, &fixture.root);
    // The startup preload lost `broken.ets`: the session's table is incomplete.
    did_open(&client, &fixture.lib, LIB);

    let position = position_of(LIB, "pick", 0);
    client
        .sender
        .send(prepare_rename_request(2, &fixture.lib, position))
        .unwrap();
    let prepared = receive_response(&client, 2);
    assert_eq!(
        prepared
            .response_result
            .expect("prepareRename always answers"),
        serde_json::to_value(pick_prepare_response()).expect("prepare response"),
        "the request-time preparation makes the position renaming-advertised"
    );

    client
        .sender
        .send(rename_request(3, &fixture.lib, position, "choose"))
        .unwrap();
    let result = receive_response(&client, 3)
        .response_result
        .expect("the prepared project answers with an edit");
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(result).expect("workspace edit");
    assert_pick_answer(
        &edit,
        &path_to_uri(&fixture.lib),
        &path_to_uri(&fixture.importer),
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// Every URI a definition answer names, whatever its scalar/array/link shape;
/// empty for `null`, so a caller can state "names nothing" and "names only the
/// open document" as separate claims instead of one null check.
fn definition_uris(result: &serde_json::Value) -> Vec<String> {
    if result.is_null() {
        return Vec::new();
    }
    let answer: lsp_types::GotoDefinitionResponse =
        serde_json::from_value(result.clone()).expect("a definition response");
    match answer {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location.uri.to_string()],
        lsp_types::GotoDefinitionResponse::Array(locations) => {
            locations.into_iter().map(|l| l.uri.to_string()).collect()
        }
        lsp_types::GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| link.target_uri.to_string())
            .collect(),
    }
}

/// The single location a definition answer carries; panics on a `null` result,
/// on an empty array, and on more than one declaration, so a test that expects
/// a resolved position cannot pass on a coincidence.
fn one_location(result: serde_json::Value) -> lsp_types::Location {
    let answer: lsp_types::GotoDefinitionResponse =
        serde_json::from_value(result).expect("a definition response");
    let mut locations = match answer {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        lsp_types::GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| lsp_types::Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    };
    assert_eq!(locations.len(), 1, "exactly one declaration: {locations:?}");
    locations.pop().expect("asserted non-empty")
}

/// The bounded attempt is not rename's alone: a **position query** whose
/// declaration the startup enumeration could not read earns the same one
/// attempt, answers the position, and then serves a repeated query and another
/// capability from the published table without a single further provider call.
///
/// This is `R1-NO-QUERY-IO` at the request layer: the only reads the whole
/// exchange performs are the attempt's, and the second answer is computed from
/// the table the first published.
#[test]
fn a_position_query_earns_the_table_it_needs_once() {
    let fixture = server_fixture();
    // The startup enumeration **lists** `lib.ets` (so the listing proves the
    // file exists) but cannot read it: the session opens with the declaration
    // published nowhere.
    fixture
        .disk
        .fail(&fixture.lib, "unreadable during the startup walk");
    let disk = Arc::new(CountingDisk::new(fixture.disk.clone()));
    let io: Arc<dyn LoaderIo> = disk.clone();
    let (client, handle) = spawn_server(&fixture, io);
    initialize(&client, &fixture.root);
    // The open happens while the declaration is still unreadable, so opening
    // the importer cannot publish it either.
    did_open(&client, &fixture.importer, IMPORTER);
    settle_after_open(&client, &fixture.importer);
    // The dependency becomes readable; only the request-time attempt may read
    // it, and the recording log below starts empty so its reads are its own.
    fixture.disk.add_file(&fixture.lib, LIB);
    fixture.disk.clear_log();
    let importer_uri = path_to_uri(&fixture.importer);
    let position = position_of(IMPORTER, "pick", 0);

    let base = disk.total_calls();
    client
        .sender
        .send(definition_request(2, &importer_uri, position))
        .unwrap();
    let first = one_location(
        receive_response(&client, 2)
            .response_result
            .expect("definition answers"),
    );
    assert_eq!(
        first.uri,
        path_to_uri(&fixture.lib).parse().expect("lib uri"),
        "the request-time attempt published the declaration the position needs"
    );
    let reads = fixture.disk.text_reads();
    assert!(
        reads.contains(&fixture.lib),
        "the attempt read the declaration it had to earn: {reads:?}"
    );
    let after_attempt = disk.total_calls();
    assert!(
        after_attempt > base,
        "earning the table took provider reads, not a guess"
    );

    // The declaration is published now. The identical query, and a different
    // capability on the same position, answer from the table and read nothing:
    // the query phase has no provider to read with.
    client
        .sender
        .send(definition_request(3, &importer_uri, position))
        .unwrap();
    assert_eq!(
        one_location(
            receive_response(&client, 3)
                .response_result
                .expect("definition answers")
        ),
        first,
        "a repeated query answers the table the attempt published"
    );
    assert_eq!(
        disk.total_calls(),
        after_attempt,
        "a repeated identical query performs no provider read"
    );
    client
        .sender
        .send(hover_request(4, &importer_uri, position))
        .unwrap();
    let hover = receive_response(&client, 4)
        .response_result
        .expect("hover always answers");
    assert!(
        !hover.is_null(),
        "the published table answers another capability: {hover:?}"
    );
    assert_eq!(
        disk.total_calls(),
        after_attempt,
        "a second capability shares the attempt and reads nothing"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The same unpublished declaration under a budget that refuses every read: the
/// position query fails closed — `null`, never a fabricated location — and the
/// whole exchange performs **no** provider call at all, on the message loop
/// (where the gate runs) or on the worker pool (where the answer is computed).
#[test]
fn a_position_query_fails_closed_when_the_attempt_cannot_read() {
    let fixture = server_fixture();
    fixture
        .disk
        .fail(&fixture.lib, "unreadable during the startup walk");
    let disk = Arc::new(CountingDisk::new(fixture.disk.clone()));
    let io: Arc<dyn LoaderIo> = disk.clone();
    let zero = LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 0,
        ..LoadBudget::default()
    };
    let (client, handle, message_loop) = spawn_server_on_the_message_loop(&fixture, io, zero);
    initialize(&client, &fixture.root);
    did_open(&client, &fixture.importer, IMPORTER);
    settle_after_open(&client, &fixture.importer);
    let loop_id = message_loop
        .lock()
        .expect("message-loop id")
        .expect("the server thread recorded its id");
    let base = disk.calls_on(loop_id);
    let total = disk.total_calls();
    let position = position_of(IMPORTER, "pick", 0);

    client
        .sender
        .send(definition_request(
            2,
            &path_to_uri(&fixture.importer),
            position,
        ))
        .unwrap();
    let result = receive_response(&client, 2)
        .response_result
        .expect("definition always answers");
    // Nothing was published, so the request cannot reach the declaration. It
    // may answer `null` or the in-file import binding (the open overlay); it
    // must never name the unpublished declaration file.
    let named = definition_uris(&result);
    assert!(
        !named.contains(&path_to_uri(&fixture.lib)),
        "an incomplete table must not name the unpublished declaration: {result}"
    );
    assert!(
        named
            .iter()
            .all(|uri| *uri == path_to_uri(&fixture.importer)),
        "the answer stays inside the open document: {result}"
    );
    assert_eq!(
        disk.total_calls(),
        total,
        "the failed-closed request performs no provider read anywhere"
    );
    assert_eq!(
        disk.calls_on(loop_id),
        base,
        "the gate runs on the message loop and cannot read the provider"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The gate and the request read nothing outside the reported attempt: the
/// `index_first_path` gate decides from published inputs and adds no provider
/// read; the one bounded attempt's reads are exactly the ones the recording
/// provider logs — including the specific declaration path the gate named; and a
/// zero-budget request performs no provider call on the message loop.
#[test]
fn the_gate_and_the_request_read_nothing_outside_the_reported_attempt() {
    // (a) The gate alone over the recording provider: the declaration is a
    // closed file, so a published-input decision cannot resolve it and must
    // leave the answer to the bounded attempt.
    let mut page = MemProject::new();
    page.open_importer_overlay();
    let position = position_of(IMPORTER, "pick", 0);
    let before = page.host.snapshot();
    let published = page.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    let reads = page.io.read_count();
    assert_eq!(
        index_first_path(&before, &context, &page.importer_uri(), position),
        Some(page.importer.clone()),
        "the unpublished declaration still asks for the bounded attempt"
    );
    assert_eq!(
        page.io.read_count(),
        reads,
        "index_first_path must decide from published inputs, not the provider"
    );

    // (b) One bounded attempt: it reads the declaration the gate named, and the
    // snapshot it publishes answers without a read of its own.
    //
    // The measurement, asserted against the *specific* path the attempt had to
    // earn — a stronger claim about what was read than "some read happened".
    let prepared = page.host.prepare_project_answer(&page.importer);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    let attempt_reads = page.io.read_count();
    let read = page.io.text_reads();
    assert!(
        attempt_reads > reads,
        "the attempt read the project through the provider: {read:?}"
    );
    assert!(
        read.contains(&page.lib),
        "the attempt read the declaration the gate named: {read:?}"
    );
    let snapshot = page.host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the attempt is not a query read"
    );
    assert!(prepare_rename(&snapshot, &page.importer_uri(), position).is_some());
    let _ = renamed_edit(&snapshot, &page.importer_uri(), position, "choose");
    assert_eq!(
        page.io.read_count(),
        attempt_reads,
        "the answering query performs no provider read"
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // (c) A real request under a zero budget: the message loop — where the gate
    // runs — must perform no provider call at all, and the table stays
    // honestly incomplete. The answering query is resolved on the worker pool
    // and may read; separating the two threads is what makes this assertion
    // about the gate rather than about the query the pool has always run.
    let fixture = server_fixture();
    let disk = Arc::new(CountingDisk::new(fixture.disk.clone()));
    let io: Arc<dyn LoaderIo> = disk.clone();
    let zero = LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 0,
        ..LoadBudget::default()
    };
    let (client, handle, message_loop) = spawn_server_on_the_message_loop(&fixture, io, zero);
    initialize(&client, &fixture.root);
    did_open(&client, &fixture.importer, IMPORTER);
    settle_after_open(&client, &fixture.importer);

    let loop_id = message_loop
        .lock()
        .expect("message-loop id")
        .expect("the server thread recorded its id");
    let base = disk.calls_on(loop_id);
    client
        .sender
        .send(prepare_rename_request(2, &fixture.importer, position))
        .unwrap();
    let response = receive_response(&client, 2);
    assert_eq!(
        disk.calls_on(loop_id),
        base,
        "the gate runs on the message loop and must not read the provider"
    );
    assert_eq!(
        response
            .response_result
            .expect("prepareRename always answers"),
        serde_json::Value::Null,
        "the incomplete table must not advertise the position"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The budget matrix: for `max_files` 0..=3 and the importer open or closed,
/// the request-time attempt records exactly the completeness a by-hand preload
/// at the same budget records; the refusal text is **byte-equal** when the table
/// stays incomplete; the structural workspace edit is equal when it completes;
/// `prepareRename` answers `None` exactly when `rename` refuses; one attempt per
/// revision is the bound; and the answering snapshot reads nothing.
#[test]
fn the_budget_matrix_is_one_attempt_with_one_answer() {
    for open_importer in [false, true] {
        for max_files in 0..=3usize {
            let budget = LoadBudget {
                max_files,
                ..LoadBudget::default()
            };
            let position = position_of(LIB, "pick", 0);

            // The state an explicit preload at this budget publishes.
            let mut by_hand = MemProject::with_budget(budget);
            by_hand.open_lib_overlay();
            if open_importer {
                by_hand.open_importer_overlay();
            }
            by_hand.host.preload_project();
            let hand = by_hand.host.snapshot();

            // The request path: one bounded attempt, then the pure answer.
            let mut attempt = MemProject::with_budget(budget);
            attempt.open_lib_overlay();
            if open_importer {
                attempt.open_importer_overlay();
            }
            let prepared = attempt.host.prepare_project_answer(&attempt.lib);
            assert_eq!(
                prepared,
                ProjectAnswerAttempt::Loaded,
                "open_importer={open_importer} max_files={max_files}"
            );
            let snapshot = attempt.host.snapshot();
            assert_eq!(
                snapshot.input_completeness(),
                hand.input_completeness(),
                "open_importer={open_importer} max_files={max_files}: completeness"
            );
            assert_eq!(
                snapshot.provider_reads(),
                0,
                "open_importer={open_importer} max_files={max_files}: the answering snapshot reads nothing"
            );

            let hand_rename = rename(&hand, &by_hand.lib_uri(), position, "choose");
            let attempt_rename = rename(&snapshot, &attempt.lib_uri(), position, "choose");
            let hand_prepare = prepare_rename(&hand, &by_hand.lib_uri(), position);
            let attempt_prepare = prepare_rename(&snapshot, &attempt.lib_uri(), position);
            assert_eq!(
                hand_prepare.is_none(),
                hand_rename.is_err(),
                "open_importer={open_importer} max_files={max_files}: by-hand agreement"
            );
            assert_eq!(
                attempt_prepare.is_none(),
                attempt_rename.is_err(),
                "open_importer={open_importer} max_files={max_files}: prepared agreement"
            );
            match (&hand_rename, &attempt_rename) {
                (
                    Err(RenameError::IncompleteProject(hand_refusal)),
                    Err(RenameError::IncompleteProject(attempt_refusal)),
                ) => {
                    assert_eq!(
                        hand_refusal.0, attempt_refusal.0,
                        "open_importer={open_importer} max_files={max_files}: refusal text"
                    );
                    assert_eq!(attempt_prepare, None);
                }
                (Ok(Some(hand_edit)), Ok(Some(attempt_edit))) => {
                    assert_same_workspace_edit(hand_edit, attempt_edit);
                    assert!(attempt_prepare.is_some());
                }
                (other_hand, other_attempt) => panic!(
                    "open_importer={open_importer} max_files={max_files}: {other_hand:?} vs {other_attempt:?}"
                ),
            }

            // One attempt per revision: a second request reads nothing; it
            // reports `AlreadyComplete` when the table proved itself and
            // `AlreadyAttempted` when the attempt could not.
            let reads = attempt.io.read_count();
            let repeated = attempt.host.prepare_project_answer(&attempt.lib);
            if snapshot.project_inputs_complete() {
                assert_eq!(
                    repeated,
                    ProjectAnswerAttempt::AlreadyComplete,
                    "open_importer={open_importer} max_files={max_files}"
                );
            } else {
                assert_eq!(
                    repeated,
                    ProjectAnswerAttempt::AlreadyAttempted,
                    "open_importer={open_importer} max_files={max_files}"
                );
            }
            assert_eq!(
                attempt.io.read_count(),
                reads,
                "open_importer={open_importer} max_files={max_files}: one attempt per revision"
            );
        }
    }
}

// -------------------------------------- the bound across requests and budgets

/// The refusal direction through the real server: when the startup enumeration
/// missed a path that stays unreadable, the first rename request still makes the
/// one bounded attempt; `prepareRename` and `rename` then agree on the refusal,
/// and every later request at the same revision reads nothing at all.
#[test]
fn a_failed_attempt_refuses_once_per_revision_through_the_server() {
    let fixture = server_fixture();
    fixture.disk.fail(&fixture.broken, "permanently unreadable");
    let disk = Arc::new(CountingDisk::new(fixture.disk.clone()));
    let io: Arc<dyn LoaderIo> = disk.clone();
    let (client, handle) = spawn_server(&fixture, io);
    initialize(&client, &fixture.root);
    did_open(&client, &fixture.importer, IMPORTER);
    std::thread::sleep(std::time::Duration::from_millis(150));

    let position = position_of(IMPORTER, "pick", 0);
    let base = disk.total_calls();

    client
        .sender
        .send(prepare_rename_request(2, &fixture.importer, position))
        .unwrap();
    let first = receive_response(&client, 2);
    let after_first = disk.total_calls();
    assert_eq!(
        first.response_result.expect("prepareRename always answers"),
        serde_json::Value::Null,
        "an unprovable table must not advertise the position"
    );
    assert!(
        after_first > base,
        "the first request must make the bounded attempt: {base} -> {after_first}"
    );

    client
        .sender
        .send(rename_request(3, &fixture.importer, position, "choose"))
        .unwrap();
    let second = receive_response(&client, 3);
    let after_second = disk.total_calls();

    client
        .sender
        .send(prepare_rename_request(4, &fixture.importer, position))
        .unwrap();
    let third = receive_response(&client, 4);
    let after_third = disk.total_calls();

    let error = second
        .response_result
        .as_ref()
        .expect_err("the incomplete table must refuse the rename");
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(
        error
            .message
            .contains("the project file table is incomplete"),
        "the refusal is the table's: {}",
        error.message
    );
    assert!(
        error.message.contains("1 path(s) could not be read"),
        "the refusal names the unreadable target: {}",
        error.message
    );
    assert_eq!(
        third.response_result.expect("prepareRename always answers"),
        serde_json::Value::Null,
        "the second prepareRename still refuses"
    );
    assert_eq!(
        after_second, after_first,
        "the second request at the same revision must read nothing: {after_first} -> {after_second}"
    );
    assert_eq!(
        after_third, after_second,
        "the third request at the same revision must read nothing: {after_second} -> {after_third}"
    );

    shutdown(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The bound is one attempt per revision, not one per declaring path: a second
/// request naming a *different* declaring file still reads nothing. A genuine
/// state move licenses exactly one more attempt — even an edit that rewrites a
/// buffer with its identical text moves the revision, and revisions are cheap
/// for a client to manufacture.
#[test]
fn the_bound_is_per_revision_and_not_per_path() {
    let mut project = MemProject::with_budget(LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    });
    project.open_lib_overlay();
    let first = project.host.prepare_project_answer(&project.lib);
    assert_eq!(first, ProjectAnswerAttempt::Loaded);
    assert!(!project.host.project_inputs_complete());
    let reads = project.io.read_count();

    let same_path = project.host.prepare_project_answer(&project.lib);
    assert_eq!(same_path, ProjectAnswerAttempt::AlreadyAttempted);
    assert_eq!(
        project.io.read_count(),
        reads,
        "a second request at the same revision reads nothing"
    );

    let other_path = project.host.prepare_project_answer(&project.importer);
    assert_eq!(
        other_path,
        ProjectAnswerAttempt::AlreadyAttempted,
        "a different declaring file at the same revision is still the same attempt"
    );
    assert_eq!(project.io.read_count(), reads);

    // A genuine state move (a no-op edit that rewrites a buffer with its
    // identical text) moves the revision and licenses exactly one fresh attempt.
    let revision_before = project.host.revision();
    project
        .host
        .change(
            &project.lib_uri(),
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: LIB.to_string(),
            }],
        )
        .expect("change applies");
    assert!(
        project.host.revision() > revision_before,
        "a no-op edit still moves the revision"
    );
    let fresh = project.host.prepare_project_answer(&project.lib);
    assert_eq!(
        fresh,
        ProjectAnswerAttempt::Loaded,
        "the edit licensed one fresh attempt"
    );
    let after_fresh = project.io.read_count();
    assert!(
        after_fresh > reads,
        "and that attempt read the project again"
    );
    let repeated = project.host.prepare_project_answer(&project.lib);
    assert_eq!(repeated, ProjectAnswerAttempt::AlreadyAttempted);
    assert_eq!(project.io.read_count(), after_fresh);
}

/// The attempt itself is the only load, and it is bounded by the configured
/// budget: a fully zero budget lets no provider call through and cuts the walk
/// short, which the completeness claim records.
#[test]
fn the_attempt_is_bounded_by_the_configured_budget() {
    let budget = LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 0,
        ..LoadBudget::default()
    };
    let mut project = MemProject::with_budget_and_texts(budget, LIB, IMPORTER);
    project.open_importer_overlay();
    let before = project.io.read_count();
    let prepared = project.host.prepare_project_answer(&project.importer);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert_eq!(
        project.io.read_count(),
        before,
        "a zero budget must let no provider call through the attempt"
    );
    assert!(
        project.host.input_completeness().truncated,
        "a zero budget cuts the walk short"
    );
}

// ---------------------------------------------------- the declined categories

/// Each category the gate declines consumes no attempt: the gate answers `None`
/// without a provider read, and the one bounded attempt stays available for a
/// later request. The every-table-state refusals keep their own message after a
/// complete preload, and the already-complete table takes the `AlreadyComplete`
/// branch.
#[test]
fn every_declined_category_consumes_no_attempt() {
    // (a) value-export: an enumeration gap, not a table gap.
    let mut value = MemProject::with_texts(VALUE_LIB, VALUE_PAGE);
    value.open_lib_overlay();
    let position = position_of(VALUE_LIB, "run", 0);
    let before = value.host.snapshot();
    let published = value.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert_eq!(
        index_first_path(&before, &context, &value.lib_uri(), position),
        None
    );
    assert_eq!(value.io.read_count(), 0, "no attempt may be consumed");
    assert_eq!(
        refusal(&before, &value.lib_uri(), position, "renamed"),
        value_export_refusal("run", "box")
    );
    // The declined gate did not record an attempt: the host still loads once.
    let prepared = value.host.prepare_project_answer(&value.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    value.host.preload_project();
    assert!(value.host.project_inputs_complete());
    let complete = value.host.snapshot();
    let published = value.host.published_inputs_for(&complete);
    let context = PublishedContext::new(&published);
    assert_eq!(
        refusal(&complete, &value.lib_uri(), position, "renamed"),
        value_export_refusal("run", "box"),
        "no complete table buys back the enumeration"
    );
    assert_eq!(
        index_first_path(&complete, &context, &value.lib_uri(), position),
        None
    );

    // (b) exported local alias: refused in every table state.
    let mut alias = MemProject::with_texts(LIB, ALIAS_PAGE);
    alias.open_importer_overlay();
    let alias_position = position_of(ALIAS_PAGE, "choose", 0);
    let before = alias.host.snapshot();
    let published = alias.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert_eq!(
        index_first_path(&before, &context, &alias.importer_uri(), alias_position),
        None
    );
    let alias_refusal = refusal(&before, &alias.importer_uri(), alias_position, "selected");
    assert!(
        !alias_refusal.contains("project file table is incomplete"),
        "the alias refusal is the shape's: {alias_refusal}"
    );
    let prepared = alias.host.prepare_project_answer(&alias.importer);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    alias.host.preload_project();
    assert!(alias.host.project_inputs_complete());
    let alias_complete = alias.host.snapshot();
    let published = alias.host.published_inputs_for(&alias_complete);
    let context = PublishedContext::new(&published);
    assert_eq!(
        refusal(
            &alias_complete,
            &alias.importer_uri(),
            alias_position,
            "selected"
        ),
        alias_refusal,
        "no complete table buys back the exported-alias refusal"
    );
    assert_eq!(
        index_first_path(
            &alias_complete,
            &context,
            &alias.importer_uri(),
            alias_position
        ),
        None
    );

    // (c) provably in-file: no table can change the answer.
    let mut local = MemProject::with_texts(LOCAL, IMPORTER);
    local.open_lib_overlay();
    let position = position_of(LOCAL, "local", 0);
    let before = local.host.snapshot();
    let published = local.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert_eq!(
        index_first_path(&before, &context, &local.lib_uri(), position),
        None
    );
    assert_eq!(local.io.read_count(), 0);
    let edit = renamed_edit(&before, &local.lib_uri(), position, "renamed");
    assert_eq!(
        edits_for(&edit, &local.lib_uri()),
        text_edits(LOCAL, "local", &[0, 1], "renamed")
    );
    let prepared = local.host.prepare_project_answer(&local.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);

    // (d) a position that resolves to nothing: no load is warranted.
    let mut blank = MemProject::new();
    blank.open_lib_overlay();
    let before = blank.host.snapshot();
    let published = blank.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    let nowhere = position_at(LIB, LIB.len());
    assert_eq!(
        index_first_path(&before, &context, &blank.lib_uri(), nowhere),
        None
    );
    assert_eq!(
        blank.io.read_count(),
        0,
        "an unresolvable position loads nothing"
    );

    // (e) already complete: the gate declines and the host answers
    // `AlreadyComplete` without a read.
    let mut complete = MemProject::new();
    complete.open_lib_overlay();
    complete.host.preload_project();
    let position = position_of(LIB, "pick", 0);
    let before = complete.host.snapshot();
    let published = complete.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert!(before.project_inputs_complete());
    let reads = complete.io.read_count();
    assert_eq!(
        index_first_path(&before, &context, &complete.lib_uri(), position),
        None
    );
    assert_eq!(complete.io.read_count(), reads);
    let prepared = complete.host.prepare_project_answer(&complete.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::AlreadyComplete);
    assert!(complete.host.project_inputs_complete());
    assert_eq!(complete.io.read_count(), reads);
}

/// The attempt counter is host state, not answer state: the snapshot a refused
/// attempt published and the snapshot a later `AlreadyAttempted` request
/// returns answer the same refusal, and the completed table is the shared parse
/// cache and workspace index.
#[test]
fn the_attempt_counter_does_not_leak_into_the_answer() {
    // Refused attempt: the two snapshots must answer identically.
    let mut project = MemProject::with_budget(LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    });
    project.open_importer_overlay();
    let position = position_of(IMPORTER, "pick", 0);
    let loaded = project.host.prepare_project_answer(&project.importer);
    assert_eq!(loaded, ProjectAnswerAttempt::Loaded);
    let loaded_message = refusal(
        &project.host.snapshot(),
        &project.importer_uri(),
        position,
        "choose",
    );
    let reads = project.io.read_count();
    let attempted = project.host.prepare_project_answer(&project.importer);
    assert_eq!(attempted, ProjectAnswerAttempt::AlreadyAttempted);
    assert_eq!(
        project.io.read_count(),
        reads,
        "the AlreadyAttempted call itself must read nothing"
    );
    assert_eq!(
        refusal(
            &project.host.snapshot(),
            &project.importer_uri(),
            position,
            "choose"
        ),
        loaded_message,
        "the attempt counter must not be observable in the answer"
    );

    // Completed attempt: the prepared table is the ordinary one.
    let mut done = MemProject::new();
    done.open_lib_overlay();
    let prepared = done.host.prepare_project_answer(&done.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert!(done.host.project_inputs_complete());
    let snapshot = done.host.snapshot();
    assert_eq!(snapshot.provider_reads(), 0);
    let lib_position = position_of(LIB, "pick", 0);
    let answer = renamed_edit(&snapshot, &done.lib_uri(), lib_position, "choose");
    assert_pick_answer(&answer, &done.lib_uri(), &done.importer_uri());
    assert_eq!(snapshot.provider_reads(), 0);
    let cache = done.host.parse_cache();
    assert!(cache.holds_path(&done.importer));
    assert!(cache.holds_path(&done.lib));
    let index = done.host.workspace_index();
    assert!(index.coverage().complete, "{:?}", index.coverage());
    assert_eq!(index.importers_of(&done.lib), vec![done.importer.clone()]);
    assert_eq!(index.status_of(&done.importer), PathStatus::Indexed);
    let other = done.lib.parent().expect("source root").join("other.ets");
    assert_eq!(index.status_of(&other), PathStatus::Indexed);
}

/// A member use this model cannot prove is declined in both table states: the
/// open page already carries the undecidable use, so the gate spends no attempt
/// even before the table is complete, and the shape's own refusal does not move
/// when it is.
///
/// The fixture's factory hands out a value no declaration spells
/// (`() => pick()` with `pick` a number). A factory that **does** spell its
/// result (` => new Box`) is provable since and is answered
/// instead; the gate's "declined in both states" property is pinned on the
/// shape that still has no proof.
#[test]
fn an_unprovable_member_use_is_declined_in_both_table_states() {
    const MEMBER_LIB: &str = "export class Box {\n  run() {}\n}\n";
    const MEMBER_PAGE: &str = "import { Box } from '../lib';\nfunction pick(): number { return 1; }\nconst make = () => pick();\nexport function f() { return make().run(); }\n";
    let mut project = MemProject::with_texts(MEMBER_LIB, MEMBER_PAGE);
    project.open_lib_overlay();
    project.open_importer_overlay();
    let position = position_of(MEMBER_LIB, "run", 0);

    let before = project.host.snapshot();
    let published = project.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    assert_eq!(
        index_first_path(&before, &context, &project.lib_uri(), position),
        None,
        "the open page already carries the undecidable use"
    );
    let message_before = refusal(&before, &project.lib_uri(), position, "go");
    assert!(
        !message_before.contains("project file table is incomplete"),
        "the refusal is the shape's even on an incomplete table: {message_before}"
    );

    // The declined gate left the one attempt available.
    let prepared = project.host.prepare_project_answer(&project.lib);
    assert_eq!(prepared, ProjectAnswerAttempt::Loaded);
    assert!(project.host.project_inputs_complete());
    let settled = project.host.snapshot();
    let settled_published = project.host.published_inputs_for(&settled);
    let settled_context = PublishedContext::new(&settled_published);
    assert_eq!(
        index_first_path(&settled, &settled_context, &project.lib_uri(), position),
        None
    );
    assert_eq!(
        refusal(&project.host.snapshot(), &project.lib_uri(), position, "go"),
        message_before,
        "the shape's message does not move with the table"
    );
}

/// The gate must not read the provider outside the load budget:
/// `index_first_path` is documented as the pure published-input decision the
/// request layer consults before the answer, and one budget bounds a request's
/// provider calls. It asserts the gate performs no provider read on a shape it
/// accepts under a zero load budget, and none while declining an
/// every-table-state refusal.
///
/// The gate is pure because the published-inputs view it decides from installs
/// a provider answering only what the load already published. Deciding from the
/// raw snapshot instead would restore the provider fallback this pins away.
#[test]
fn the_gate_must_not_read_the_provider_outside_the_load_budget() {
    let budget = LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 0,
        ..LoadBudget::default()
    };
    // (a) The gate alone over the recording provider: the declaration is a
    // closed file, so a published-input decision cannot resolve it and must
    // leave the answer to the bounded attempt.
    let mut page = MemProject::with_budget_and_texts(budget, LIB, IMPORTER);
    page.open_importer_overlay();
    let before = page.host.snapshot();
    let reads = page.io.read_count();
    let published = page.host.published_inputs_for(&before);
    let context = PublishedContext::new(&published);
    let gate = index_first_path(
        &before,
        &context,
        &page.importer_uri(),
        position_of(IMPORTER, "pick", 0),
    );
    assert_eq!(gate, Some(page.importer.clone()));
    assert_eq!(
        page.io.read_count(),
        reads,
        "index_first_path must decide from published inputs, not the provider"
    );

    // (b) A declined every-table-state refusal must not read the closed
    // declaration to decide the alias shape.
    let mut alias = MemProject::with_texts(LIB, ALIAS_PAGE);
    alias.open_importer_overlay();
    let reads = alias.io.read_count();
    let alias_before = alias.host.snapshot();
    let alias_published = alias.host.published_inputs_for(&alias_before);
    let alias_context = PublishedContext::new(&alias_published);
    let gate = index_first_path(
        &alias_before,
        &alias_context,
        &alias.importer_uri(),
        position_of(ALIAS_PAGE, "choose", 0),
    );
    assert_eq!(gate, None);
    assert_eq!(
        alias.io.read_count(),
        reads,
        "a declined shape must not read the provider either"
    );
}
