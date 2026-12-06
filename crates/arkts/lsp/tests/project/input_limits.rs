//! The two input-boundary limits, measured at every route that can cross them:
//! the **per-file size cap** on the loader seam, and the **`LoadBudget`**
//! accounting every load route shares.
//!
//! # The size cap
//!
//! No provider may return text larger than
//! [`MAX_INPUT_FILE_BYTES`](arkts_lsp::base_db::MAX_INPUT_FILE_BYTES): the cap
//! is the precondition of the crate's `u32` offset model, not a resource
//! preference. The properties asserted here are the ones that matter to a
//! caller:
//!
//! * an oversized file is refused **before** its content is read (the
//!   provider's own op log shows no content read, only the size question);
//! * the refusal is **not absence**: it lands in `LoadReport::failures`, never
//!   in `removed`, and the transaction publishes no absent input for it — a
//!   project file that exists must not be withdrawn because it is too large to
//!   hold;
//! * it **withdraws the completeness claim** (`InputCompleteness::failures`),
//!   so no whole-project answer may be trusted over a table that lacks it;
//! * it is **observable**: the loader's report names the path and the reason,
//!   and the server tells the client (a `window/logMessage` warning) — for the
//!   preload and for a watched-file batch, the two routes whose reports nothing
//!   else answers with.
//!
//! # The budget
//!
//! `LoadBudget` is the crate's declared bound on one load. The property this
//! file pins is that **no route can perform a provider read past it without the
//! budget recording a refusal**: the explicit `load_file`/`load_dir` entries
//! (which the watcher uses to classify events) are budget-aware exactly like
//! the closure walk, the directory scan, the package scan and the resolver
//! probes — the same counters, one refusal predicate — so a burst of
//! watched-file events cannot drive provider reads past `max_files`/`max_dirs`.
//!
//! Every fixture is hermetic: an in-memory provider for text, a real (tiny)
//! manifest tree only where discovery requires one, and no sleeps — sequencing
//! is by received messages.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::loader::{LoadBudget, LoadError, ProjectLoader};
use arkts_lsp::base_db::{
    InputView, Inputs, MAX_INPUT_FILE_BYTES, MemLoaderIo, SeamMemo, SeamView,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::LanguageKind;
use arkts_lsp_test_support::protocol::await_preload;
use lsp_server::{Connection, Message, Request, RequestId};

// ---------------------------------------------------------------- the cap

/// A fixture text one byte past the cap.
///
/// It is injected **through the hermetic provider** (an in-memory string, no
/// file on disk) and is small enough that the refusal happens at the size
/// question: both providers answer `file_size` without reading the content, and
/// the memo refuses before the content read — which is what keeps this fixture
/// cheap and what `an_oversized_file_is_past_the_cap_before_its_content_is_read`
/// observes directly.
fn oversized_text() -> String {
    "x".repeat(MAX_INPUT_FILE_BYTES as usize + 1)
}

/// A one-module project rooted at `root` with source root `<root>/src`.
///
/// Built in memory: the loader and the host are driven with an explicit
/// [`ProjectModel`], so nothing here needs a real manifest tree (only the
/// server sessions below do, because discovery reads manifests through
/// `std::fs`).
fn project_model(root: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(root),
        workspace_uri: arkts_lsp::text::path_to_uri(Path::new(root)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(root),
            source_root: PathBuf::from(root).join("src"),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(root).join("oh_modules")],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "input-limits".to_string(),
    })
}

/// A host over `io` with an in-memory project rooted at `/p`.
fn host_over(io: Arc<dyn arkts_lsp::base_db::LoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project_model("/p"), Arc::new(SdkModel::empty()), io)
}

fn huge() -> PathBuf {
    PathBuf::from("/p/src/huge.ets")
}

fn main_file() -> PathBuf {
    PathBuf::from("/p/src/main.ets")
}

fn lib_file() -> PathBuf {
    PathBuf::from("/p/src/lib.ets")
}

/// The seam refuses the oversized path before any content read: the provider is
/// asked for its size, never for its text.
#[test]
fn an_oversized_file_is_past_the_cap_before_its_content_is_read() {
    let io = MemLoaderIo::new();
    io.add_file(huge(), oversized_text());
    io.clear_log();

    let memo = SeamMemo::new();
    let error = memo
        .read_text(&io, &huge())
        .expect_err("past the per-file input limit");
    assert!(
        !error.is_not_found(),
        "the file exists: a size refusal must never read as absence"
    );
    assert!(
        error.to_string().contains("per-file input limit"),
        "the refusal names the limit: {error}"
    );
    assert_eq!(
        io.read_count(),
        0,
        "the refusal is decided from the provider's size answer: its content was never read"
    );
    assert_eq!(
        memo.text_calls(),
        1,
        "the refusal is an attempted provider read, so the budget counts it"
    );

    // The same file through a view: the refusal travels as an unavailable
    // answer, never as a missing one.
    let view = SeamView::with_memo(&io, Arc::new(SeamMemo::new()));
    assert!(view.text(&huge()).is_none());
    assert_eq!(io.read_count(), 0, "and still no content read");
}

/// A refused file is a **failure**, not a removal: the walk keeps going, the
/// transaction publishes no absence for it, and the count of provider reads
/// includes the refused one (the budget counts attempted reads).
#[test]
fn an_oversized_seed_is_a_failure_and_never_a_removal() {
    let io = MemLoaderIo::new();
    io.add_file(huge(), oversized_text());
    io.add_file(main_file(), "import './lib';\n");
    io.add_file(lib_file(), "export const lib = 1;\n");
    let project = project_model("/p");
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(&io, &project, &sdk);
    let report = loader.load_reachable(&[huge(), main_file()]);

    assert_eq!(report.failures.len(), 1, "the oversized file is a failure");
    assert_eq!(report.failures[0].0, huge());
    assert!(!report.failures[0].1.is_not_found());
    assert!(
        report.removed.is_empty(),
        "the file exists on disk: nothing may be withdrawn for it"
    );
    assert!(
        !report.truncated,
        "a size refusal is not a budget stop: it says nothing about the walk"
    );
    assert_eq!(
        report.provider_files, 3,
        "each attempted provider read is counted: the refused one and the two that succeeded"
    );
    assert_eq!(report.files, 2, "main and lib were still read");

    let transaction = loader.transaction();
    let mut inputs = Inputs::new();
    transaction.apply(&mut inputs);
    assert!(
        !inputs.is_absent_file(&huge()),
        "an oversized file must never be published as absent"
    );
    assert!(inputs.file(&huge()).is_none());
    assert!(inputs.file(&main_file()).is_some());
}

/// One oversized check target withdraws the whole-project claim: `loaded` is
/// short of `targets` **and** `failures` is non-zero, so `is_complete()` is
/// false. The control (the same fixture with a small file) is complete, so the
/// assertion is about the refusal and not about the fixture.
#[test]
fn a_project_with_one_oversized_target_cannot_claim_completeness() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(main_file(), "export const main = 1;\n")
        .add_file(huge(), oversized_text());
    let mut host = host_over(io.clone());
    let load = host.preload_project();

    assert_eq!(load.targets.len(), 2, "both source files are enumerated");
    assert_eq!(load.report.failures.len(), 1);
    let completeness = host.input_completeness();
    assert_eq!(completeness.failures, 1);
    assert!(
        !host.project_inputs_complete(),
        "a table missing a refused file may not be claimed complete: {completeness:?}"
    );

    // The control: the same project without the oversized file is complete, so
    // the incompleteness above is the refusal's doing.
    let control = Arc::new(MemLoaderIo::new());
    control
        .add_file(main_file(), "export const main = 1;\n")
        .add_file("/p/src/small.ets", "export const small = 1;\n");
    let mut control_host = host_over(control);
    control_host.preload_project();
    assert!(control_host.project_inputs_complete());
}

/// A watched-file event for an oversized file is refused like any other read,
/// reported in the batch's load report, and publishes no absence: the client's
/// event says the file is there, and the refusal says the server cannot hold
/// it — never that it is gone.
#[test]
fn a_watched_oversized_file_is_reported_and_never_published_as_absent() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(main_file(), "export const main = 1;\n")
        .add_file(huge(), oversized_text());
    let mut host = host_over(io.clone());
    host.preload_project();
    assert!(
        !host.project_inputs_complete(),
        "the preload refused the oversized target and says so"
    );

    let report =
        host.apply_watched_changes(&[WatchedChange::new(huge(), WatchedChangeKind::Created)]);
    assert_eq!(report.load.failures.len(), 1);
    assert_eq!(report.load.failures[0].0, huge());
    assert!(!report.load.truncated);
    assert!(
        !host.inputs().is_absent_file(&huge()),
        "the event said the file is there; a refusal is not evidence of absence"
    );
}

// ------------------------------------------------------------ the budget

/// `load_file` — the explicit single-file route the watcher's classification
/// probe uses — refuses past `max_files`, records truncation, reports an
/// **unavailable** read (not a missing one), and never reaches the provider.
#[test]
fn an_explicit_file_load_is_refused_past_the_budget() {
    let io = MemLoaderIo::new();
    io.add_file(main_file(), "export const main = 1;\n");
    let project = project_model("/p");
    let sdk = SdkModel::empty();

    let mut control = ProjectLoader::new(&io, &project, &sdk);
    control.load_file(&main_file()).expect("within the budget");
    assert_eq!(io.text_reads(), vec![main_file()]);

    io.clear_log();
    let mut bounded = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    });
    let error = bounded
        .load_file(&main_file())
        .expect_err("the file budget is spent");
    assert!(matches!(error, LoadError::Text { .. }));
    assert!(
        !error.error().is_not_found(),
        "a budget stop is no evidence of absence"
    );
    let report = bounded.report();
    assert!(report.truncated, "the refusal is recorded as truncation");
    assert!(
        report.failures.is_empty(),
        "a refusal is not a failure: the file may be perfectly readable"
    );
    assert_eq!(
        io.read_count(),
        0,
        "the provider was never asked: the budget refused the read before it"
    );
}

/// `load_dir` is governed the same way, from the directory budget.
#[test]
fn an_explicit_directory_load_is_refused_past_the_budget() {
    let io = MemLoaderIo::new();
    io.add_file(main_file(), "export const main = 1;\n");
    let project = project_model("/p");
    let sdk = SdkModel::empty();

    let mut control = ProjectLoader::new(&io, &project, &sdk);
    control
        .load_dir(Path::new("/p/src"))
        .expect("within the budget");
    assert_eq!(io.dir_reads(), vec![PathBuf::from("/p/src")]);

    io.clear_log();
    let mut bounded = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
        max_dirs: 0,
        ..LoadBudget::default()
    });
    let error = bounded
        .load_dir(Path::new("/p/src"))
        .expect_err("the directory budget is spent");
    assert!(matches!(error, LoadError::Dir { .. }));
    assert!(!error.error().is_not_found());
    assert!(bounded.report().truncated);
    assert_eq!(io.read_count(), 0, "the provider was never asked");
}

/// **Every** load route spends the same budget and records its own refusal.
///
/// The five ways a load can read — the explicit file and directory loads, the
/// closure walk, the check-target enumeration, and the enumeration-and-walk a
/// preload runs — are driven here with a spent budget, and the provider's log
/// must stay empty: a route that forgot the budget would show a read.
#[test]
fn every_load_route_spends_the_same_budget_and_records_its_refusal() {
    let io = MemLoaderIo::new();
    io.add_file(main_file(), "import './lib';\n");
    io.add_file(lib_file(), "export const lib = 1;\n");
    let project = project_model("/p");
    let sdk = SdkModel::empty();
    let spent = LoadBudget {
        max_files: 0,
        max_dirs: 0,
        max_rounds: 4,
        ..LoadBudget::default()
    };

    let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(spent);
    assert!(loader.load_file(&main_file()).is_err());
    assert!(loader.report().truncated, "load_file records the refusal");

    let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(spent);
    assert!(loader.load_dir(Path::new("/p/src")).is_err());
    assert!(loader.report().truncated, "load_dir records the refusal");

    let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(spent);
    assert!(loader.load_reachable(&[main_file()]).truncated);

    let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(spent);
    assert!(
        loader.source_targets().is_empty(),
        "the enumeration stops at the spent directory budget"
    );
    assert!(loader.report().truncated);

    let mut loader = ProjectLoader::new(&io, &project, &sdk).with_budget(spent);
    let load = loader.load_project(&[]);
    assert!(load.report.truncated);

    assert_eq!(
        io.read_count(),
        0,
        "no route performed a provider read past the budget: {:?}",
        io.log()
    );
}

/// The module manifest is read **after** the walk, so a budget that covers
/// exactly the project's own pages still publishes every one of them.
///
/// The manifest names the module as a workspace package and the
/// entry probe that follows it is the only read that can reach a module-root
/// barrel. Neither may be ordered ahead of the walk: a manifest read that spent
/// the file budget first would leave the second page unpublished *and* mark the
/// load truncated — a whole-project answer withdrawn over an input the walk
/// never needed.
///
/// Three manifest reads now follow the walk — `build-profile.json5` plus each
/// module's `oh-package.json5` and `module.json5` — because the declared HSP
/// dependency graph is project input a query must not re-read from the disk
/// so the control's budget is the two walked pages plus those three
/// manifests plus the entry probe. It shows what the extra reads buy: the
/// package's entry becomes a published input.
#[test]
fn a_budget_spent_by_the_walk_still_publishes_every_walked_page() {
    let io = MemLoaderIo::new();
    io.add_file("/p/src/a.ets", "export const a = 1;\n")
        .add_file("/p/src/b.ets", "export const b = 1;\n")
        .add_file(
            "/p/oh-package.json5",
            "{ \"name\": \"@ohos/common\", \"main\": \"Index.ets\" }\n",
        )
        .add_file("/p/Index.ets", "export const common = 1;\n");
    let project = project_model("/p");
    let sdk = SdkModel::empty();

    // Exactly the two pages the source-root plan walks: no room left for the
    // manifest that follows, nor for the entry probe after it.
    let mut bounded = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
        max_files: 2,
        ..LoadBudget::default()
    });
    let load = bounded.load_project(&[]);
    assert_eq!(
        load.targets,
        vec![PathBuf::from("/p/src/a.ets"), PathBuf::from("/p/src/b.ets")],
        "the source-root plan enumerates both pages"
    );

    let mut inputs = Inputs::new();
    bounded.transaction().apply(&mut inputs);
    assert!(
        inputs.file(Path::new("/p/src/a.ets")).is_some(),
        "the first walked page is published: {:?}",
        load.report
    );
    assert!(
        inputs.file(Path::new("/p/src/b.ets")).is_some(),
        "the second walked page is published: {:?}",
        load.report
    );
    assert_eq!(
        load.report.files, 2,
        "both walked pages and nothing else: {:?}",
        load.report
    );
    assert!(
        !load.report.truncated,
        "the follow-up reads are optional to the walk, not walk truncation: {:?}",
        load.report
    );
    assert!(
        inputs.held_text(Path::new("/p/Index.ets")).is_none(),
        "the refused entry probe fabricated no entry"
    );

    // The control: budget for the two walked pages, the five project-level
    // configuration descriptors (including the AppScope/hvigor/code-linter
    // documents the configuration pass publishes), the module manifests and
    // lock, and then the module-root barrel, which becomes a
    // published input for the query.
    let mut control = ProjectLoader::new(&io, &project, &sdk).with_budget(LoadBudget {
        max_files: 12,
        ..LoadBudget::default()
    });
    let control_load = control.load_project(&[]);
    assert!(!control_load.report.truncated, "{:?}", control_load.report);
    let mut inputs = Inputs::new();
    control.transaction().apply(&mut inputs);
    assert!(
        inputs.held_text(Path::new("/p/Index.ets")).is_some(),
        "within budget the workspace package's entry is a published input"
    );
}

/// A burst of watched-file events is a load like any other: with the file
/// budget spent the batch reads no file — neither through the closure walk nor
/// through the classification probe — and says so in its report. The control
///  does read the file, so the
/// assertion is about the budget and not about the event mapping.
#[test]
fn a_watched_file_batch_cannot_read_past_the_budget() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(main_file(), "export const main = 1;\n");
    io.add_file("/p/src/notes.txt", "notes\n");
    let mut host = host_over(io.clone()).with_load_budget(LoadBudget {
        max_files: 0,
        ..LoadBudget::default()
    });
    let report = host.apply_watched_changes(&[
        WatchedChange::new(main_file(), WatchedChangeKind::Changed),
        // An extension the batch cannot classify without probing the provider:
        // the probe is the second route a spent budget must stop.
        WatchedChange::new("/p/src/notes.txt", WatchedChangeKind::Created),
    ]);
    assert!(
        report.load.truncated,
        "the batch reports the budget stop: {:?}",
        report.load
    );
    assert!(
        io.text_reads().is_empty(),
        "no file read reached the provider: {:?}",
        io.log()
    );
    assert_eq!(report.load.provider_files, 0);

    let control = Arc::new(MemLoaderIo::new());
    control.add_file(main_file(), "export const main = 1;\n");
    let mut control_host = host_over(control.clone());
    let report = control_host
        .apply_watched_changes(&[WatchedChange::new(main_file(), WatchedChangeKind::Changed)]);
    assert!(
        control.text_reads().contains(&main_file()),
        "the control batch reads the changed file"
    );
    assert!(!report.load.truncated);
}

// --------------------------------------------------- the server tells the client

/// A real manifest tree on disk whose source text the injected provider answers
/// from memory.
///
/// Discovery runs before any load and reads the project's manifests from the
/// real filesystem (the seam is what the *load* reads through), so the server
/// tests need a discoverable tree; everything after discovery goes through the
/// recording provider.
struct ServerFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    io: Arc<MemLoaderIo>,
    huge: PathBuf,
}

const PAGE_TEXT: &str = "import { helper } from '../helper';\nconst total = helper;\n";
const HELPER_TEXT: &str = "export const helper = 1;\n";

const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

impl ServerFixture {
    /// The fixture without the oversized file: `with_huge_file` adds one.
    fn new() -> ServerFixture {
        let temp = tempfile::Builder::new()
            .prefix("input limits Ω #")
            .tempdir()
            .expect("tempdir");
        let root = temp.path().to_path_buf();
        let ets = root.join("entry/src/main/ets");
        std::fs::create_dir_all(ets.join("pages")).expect("source root");
        std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
        std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
            .expect("module manifest");
        let page = ets.join("pages/Index.ets");
        let helper = ets.join("helper.ets");
        std::fs::write(&page, PAGE_TEXT).expect("page");
        std::fs::write(&helper, HELPER_TEXT).expect("helper");
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(&page, PAGE_TEXT).add_file(&helper, HELPER_TEXT);
        ServerFixture {
            _temp: temp,
            root,
            io,
            huge: ets.join("pages/Huge.ets"),
        }
    }

    /// Register a source file past the per-file size cap under `pages/`, so the
    /// *preload* enumerates it as a check target and the seam refuses to read it.
    fn with_huge_file(self) -> ServerFixture {
        self.io.add_file(&self.huge, oversized_text());
        self
    }

    fn config(&self) -> ServerConfig {
        ServerConfig::new(
            self.root.clone(),
            self._temp.path().join("sdk"),
            self._temp.path().join("cache"),
        )
    }

    /// A session over this fixture: the server thread and the client's end.
    fn session(
        &self,
        config: ServerConfig,
    ) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
        let (server, client) = Connection::memory();
        let io = self.io.clone();
        let handle = std::thread::spawn(move || {
            arkts_lsp::server::run_connection_with_io(server, config, io)
        });
        (client, handle)
    }
}

fn initialize_request(id: i32, root: &Path) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "initialize".to_string(),
        lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: lsp_types::Uri::from_str(&arkts_lsp::text::path_to_uri(root))
                    .expect("workspace uri"),
                name: "input-limits".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        },
    ))
}

/// The response answering request `id`, with every notification in between
/// handed to `observe`.
fn next_response(
    connection: &Connection,
    id: i32,
    mut observe: impl FnMut(&Message),
) -> lsp_server::Response {
    loop {
        let message = connection
            .receiver
            .recv()
            .expect("the session is alive until the response arrives");
        if let Message::Response(response) = message {
            if response.id == RequestId::from(id) {
                return response;
            }
            continue;
        }
        observe(&message);
    }
}

/// The log message text of `message`, when it is one.
fn log_message(message: &Message) -> Option<String> {
    let Message::Notification(notification) = message else {
        return None;
    };
    if notification.method != "window/logMessage" {
        return None;
    }
    let params: lsp_types::LogMessageParams =
        serde_json::from_value(notification.params.clone()).expect("logMessage params");
    assert_eq!(
        params.typ,
        lsp_types::MessageType::WARNING,
        "a refused load is a warning, not a note in the log"
    );
    Some(params.message)
}

/// The preload's refusal is told to the client **before** the initialize
/// response, so a client that logs the session learns which file the server
/// could not read and why — a project the server answers from only in part must
/// not look like a project it read whole.
#[test]
fn the_preload_tells_the_client_which_file_it_refused() {
    let fixture = ServerFixture::new().with_huge_file();
    let (client, handle) = fixture.session(fixture.config());

    client
        .sender
        .send(initialize_request(1, &fixture.root))
        .expect("send initialize");
    let mut traces: Vec<String> = Vec::new();
    let response = next_response(&client, 1, |message| {
        if let Some(text) = log_message(message) {
            traces.push(text);
        }
    });
    assert!(
        response.response_result.is_ok(),
        "a refused file is not a failed handshake"
    );
    client
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "initialized".to_string(),
            lsp_types::InitializedParams {},
        )))
        .expect("send initialized");

    // The preload is stepped, so its gap trace is sent when the
    // build reaches its terminal step rather than before the handshake returns.
    // Wait for that step — collecting whatever the wait reads past, which is
    // where the trace will be — and then look for it.
    let passed = await_preload(&client);
    traces.extend(passed.iter().filter_map(log_message));

    // The subject names the **build** rather than the preload, because that is
    // what ran: the initialize preload is one stepped build, and its terminal
    // step is where the report exists to be traced.
    let trace = traces
        .iter()
        .find(|text| text.contains("the project build"))
        .unwrap_or_else(|| panic!("the preload's refusal reached the client: {traces:?}"));
    assert!(
        trace.contains("a project file")
            && !trace.contains("Huge.ets")
            && !trace.contains(&fixture.root.display().to_string()),
        "the trace names the refused file only as a path category: {trace}"
    );
    assert!(
        trace.contains(&MAX_INPUT_FILE_BYTES.to_string()),
        "the trace names the limit: {trace}"
    );
    assert!(
        trace.contains("1 path(s) could not be read"),
        "the trace counts what it refused: {trace}"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "shutdown".to_string(),
            serde_json::Value::Null,
        )))
        .expect("send shutdown");
    let _ = next_response(&client, 2, |_| {});
    client
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "exit".to_string(),
            serde_json::Value::Null,
        )))
        .expect("send exit");
    handle.join().expect("server thread").expect("clean exit");
}

/// A watched-file batch that could not read the file it was told about says so
/// too: the batch's report is dropped by the protocol (nothing answers with
/// it), and this trace is the only place the path and the reason survive.
#[test]
fn a_watched_oversized_file_is_told_to_the_client() {
    let fixture = ServerFixture::new();
    let (client, handle) = fixture.session(fixture.config());

    client
        .sender
        .send(initialize_request(1, &fixture.root))
        .expect("send initialize");
    let mut traces: Vec<String> = Vec::new();
    let response = next_response(&client, 1, |message| {
        if let Some(text) = log_message(message) {
            traces.push(text);
        }
    });
    assert!(response.response_result.is_ok());
    assert!(
        traces.is_empty(),
        "a clean preload says nothing: {traces:?}"
    );
    client
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "initialized".to_string(),
            lsp_types::InitializedParams {},
        )))
        .expect("send initialized");

    // The file appears *after* the preload (the client's event is the
    // observation), and it is past the cap.
    fixture.io.add_file(&fixture.huge, oversized_text());
    client
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "workspace/didChangeWatchedFiles".to_string(),
            lsp_types::DidChangeWatchedFilesParams {
                changes: vec![lsp_types::FileEvent {
                    uri: lsp_types::Uri::from_str(&arkts_lsp::text::path_to_uri(&fixture.huge))
                        .expect("watched uri"),
                    typ: lsp_types::FileChangeType::CREATED,
                }],
            },
        )))
        .expect("send watched files");

    // The shutdown request after the batch is the barrier: the state owner
    // applies the batch (and sends its trace) before it reads the next message,
    // so the shutdown response arriving means the trace is already sent.
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "shutdown".to_string(),
            serde_json::Value::Null,
        )))
        .expect("send shutdown");
    let response = next_response(&client, 2, |message| {
        if let Some(text) = log_message(message) {
            traces.push(text);
        }
    });
    assert!(response.response_result.is_ok());

    let trace = traces
        .iter()
        .find(|text| text.contains("watched-file batch"))
        .unwrap_or_else(|| panic!("the batch's refusal reached the client: {traces:?}"));
    assert!(
        trace.contains("a project file")
            && !trace.contains("Huge.ets")
            && !trace.contains(&fixture.root.display().to_string()),
        "the trace names the refused file only as a path category: {trace}"
    );
    assert!(
        trace.contains(&MAX_INPUT_FILE_BYTES.to_string()),
        "the trace names the limit: {trace}"
    );
    assert!(
        trace.contains("1 path(s) could not be read"),
        "the trace counts what it refused: {trace}"
    );

    client
        .sender
        .send(Message::Notification(lsp_server::Notification::new(
            "exit".to_string(),
            serde_json::Value::Null,
        )))
        .expect("send exit");
    handle.join().expect("server thread").expect("clean exit");
}
