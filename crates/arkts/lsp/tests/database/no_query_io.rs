//! R1-NO-QUERY-IO: a query answers from the snapshot's frozen inputs, never
//! from the live filesystem behind the snapshot's back.
//!
//! The resolution diagnostic stage in
//! `features::diagnostics::stages::resolution_diagnostics` builds its package
//! index and resolves every specifier through the snapshot's input view. It
//! must not use the `FsLoaderIo` conveniences — `PackageIndex::scan(&roots)`
//! and the six-argument `resolve_import(...)` — that read the real filesystem,
//! because the answer would then depend on live disk state no input revision
//! describes.
//!
//! # The miss policy, stated honestly
//!
//! A snapshot that has not published an input the ladder needs is *not*
//! answered with a fabricated "not found": the view is the layered one (frozen
//! inputs first, the snapshot's provider on a miss), so the miss is a real,
//! memoized provider read, counted by
//! [`AnalysisSnapshot::provider_reads`], and the stage keeps the behaviour the
//! resolution ladder always had (candidate ladder answers false -> `NotFound`
//! -> 4001/4002). Publishing the import closure ahead of the query is what
//! makes the same query perform zero provider reads. Returning "cannot decide"
//! (no diagnostic at all) instead was rejected because the existing diagnostic
//! output of every un-preloaded document would silently lose 4001/4002 — a
//! coverage regression for the editor path.
//!
//! # Coverage
//!
//! * success — a preloaded snapshot answers relative, package and SDK imports
//!   from its inputs, byte-identically on repetition, with zero provider
//!   reads; the whole diagnostic pipeline and every feature query are probed
//!   under a provider that refuses (or panics on) any read;
//! * boundary — a published absent candidate and a published absent
//!   `oh_modules` root answer 4002/4001 without any provider round trip; an
//!   *unpublished* input is a real, counted miss that reads the real provider
//!   and invents nothing; an unlistable directory is reported, never silently
//!   ignored;
//! * absence — an absent file answers its own directory probe from the inputs
//!   and withdraws neither its parent nor its subtree;
//! * failure — an import escaping the project root, a file outside every
//!   module, a partial input table and an unreadable provider answer are
//!   reported and never panic;
//! * recovery — a miss stays a miss on the snapshot that saw it, and the next
//!   load that publishes the input makes the next snapshot answer correctly
//!   with zero reads;
//! * ranges — the byte range -> UTF-16 conversion is unaffected by non-ASCII
//!   text inside the anchored import statement;
//! * paths — a relative path is not a query identity: the path-keyed APIs are
//!   keyed by absolute paths and never reach the query path;
//! * audit — `src/features/**` production code reaches neither the filesystem
//!   nor a boundary convenience, and `src/resolution/**` may only contain the
//!   conveniences' own definitions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{
    DEFAULT_DIR_ENTRY_LIMIT, DirAnswer, DirCursor, DirPage, InputError, InputTransaction,
    InputView, LoaderIo, MemLoaderIo,
};
use arkts_lsp::features::code_action::code_actions;
use arkts_lsp::features::completion::completion;
use arkts_lsp::features::definition::{definition, definitions};
use arkts_lsp::features::diagnostics::{
    document_diagnostics, internal_diagnostics, stages, to_lsp_diagnostic, workspace_report_once,
};
use arkts_lsp::features::document_symbol::document_symbols;
use arkts_lsp::features::folding::folding_ranges;
use arkts_lsp::features::highlight::document_highlight;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::rename;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::imports::{ImportResolution, resolve_import_in};
use arkts_lsp::resolution::packages::PackageIndex;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::resolution::target::ModuleTarget;
use arkts_lsp::syntax::parse_with_config;
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::coords::{line_range, position_of};
use arkts_lsp_test_support::protocol::path_uri as uri;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/noio/project";
const ETS: &str = "/noio/project/entry/src/main/ets";
const MAIN: &str = "/noio/project/entry/src/main/ets/main.ets";
const LIB: &str = "/noio/project/entry/src/main/ets/lib.ets";
const LATE: &str = "/noio/project/entry/src/main/ets/late.ets";
const SUB: &str = "/noio/project/entry/src/main/ets/sub";
const SUB_MOD: &str = "/noio/project/entry/src/main/ets/sub/mod.ets";
const UTF16: &str = "/noio/project/entry/src/main/ets/utf16.ets";
const GHOST: &str = "/noio/project/entry/src/main/ets/ghost.ets";
const GHOST_CHILD: &str = "/noio/project/entry/src/main/ets/ghost.ets/index.ets";
const BROKEN: &str = "/noio/project/entry/src/main/ets/broken.ets";
const OH_MODULES: &str = "/noio/project/oh_modules";
const PKG: &str = "/noio/project/oh_modules/some-lib";
const SDK_ROOT: &str = "/noio/sdk";
const SDK_DECL: &str = "/noio/sdk/openharmony/ets/api/@ohos.ability.d.ts";

/// Relative, package and SDK imports in one file: all three ladders of the
/// resolution stage. Every binding is **used**, so the file's own pipeline
/// answer is empty and the codes the assertions below read are the resolution
/// codes alone — an unreferenced binding would also carry the declaration
/// stage's unused-import warning.
const MAIN_TEXT: &str = "import { helper } from './lib';\n\
                          import { packed } from 'some-lib';\n\
                          import { ability } from '@ohos.ability';\n\
                          export const total = helper + packed + ability;\n";
/// The same three lanes without the SDK specifier: used to separate a query's
/// own resolution reads from the SDK-declaration probe every binding of an SDK
/// import performs.
const MAIN_NO_SDK_TEXT: &str = "import { helper } from './lib';\n\
                                import { packed } from 'some-lib';\n\
                                export const total = helper + packed;\n";
const LIB_TEXT: &str = "export const helper = 1;\n";
/// A file nobody preloaded: its `./sub/mod` import probes a directory the
/// first load never listed.
const LATE_TEXT: &str = "import { mod } from './sub/mod';\n\
                         export const late = mod;\n";
/// An import whose target is published as absent by the load that probed it.
const GONE_TEXT: &str = "import { gone } from './gone';\n\
                         export const x = 1;\n";
/// A published-but-broken document: two missing imports (relative -> 4002,
/// bare -> 4001) plus two `any` uses (6001), so the deterministic projection
/// carries resolution and restriction diagnostics side by side. Both missing
/// bindings are still read and all lesson fixtures are exported, so no unrelated
/// unused-declaration warning enters the corpus this test pins.
const BROKEN_TEXT: &str = "import { gone } from './missing';\n\
                           import { pack } from 'no-such-package';\n\
                           export const a: any = 1;\n\
                           export const b: any = a;\n\
                           export const c = gone;\n\
                           export const d = pack;\n";
/// A non-ASCII comment sits inside the anchored import statement, so a
/// byte-offset range and a UTF-16 range differ (`变量` is 6 bytes but 2 UTF-16
/// units, `😀` is 4 bytes but a 2-unit surrogate pair).
const UTF16_TEXT: &str = "import { /* 变量😀 */ missing } from './gone';\n\
                           export const total = 1;\n";

/// The fixture provider: an in-memory disk that records every read and can be
/// frozen or armed. A frozen provider refuses every read and an armed one
/// panics on every read, so a query that *reaches* the provider cannot be
/// answered by accident — the only way to produce the preload's answer is to
/// read the snapshot's frozen inputs.
#[derive(Debug)]
struct GatedDisk {
    disk: MemLoaderIo,
    frozen: AtomicBool,
    armed: AtomicBool,
    reads: Mutex<Vec<PathBuf>>,
}

impl GatedDisk {
    fn new() -> GatedDisk {
        GatedDisk {
            disk: MemLoaderIo::new(),
            frozen: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            reads: Mutex::new(Vec::new()),
        }
    }

    fn add_file(&self, path: impl Into<PathBuf>, text: impl Into<String>) -> &GatedDisk {
        self.disk.add_file(path, text);
        self
    }

    /// Make reads of `path` fail with [`InputError::Unreadable`] (an
    /// unlistable directory: the POSIX `chmod 111` shape).
    fn fail(&self, path: impl Into<PathBuf>, message: impl Into<String>) -> &GatedDisk {
        self.disk.fail(path, message);
        self
    }

    /// Remove a registered file or directory (and detach it from its parent
    /// listing).
    fn remove(&self, path: impl Into<PathBuf>) -> &GatedDisk {
        self.disk.remove(path);
        self
    }

    /// Refuse every read from now on.
    fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    fn thaw(&self) {
        self.frozen.store(false, Ordering::SeqCst);
    }

    /// Panic on every read from now on, and return the current read count as a
    /// watermark so a caught panic can be attributed to one query. A panic is
    /// the hard evidence: a read count can be argued about (`the counter missed
    /// it, but no answer changed`); a panic on the query path cannot.
    fn arm(&self) -> usize {
        let watermark = self.read_count();
        self.armed.store(true, Ordering::SeqCst);
        watermark
    }

    /// Every path a read was attempted for, in call order.
    fn reads(&self) -> Vec<PathBuf> {
        self.reads.lock().expect("read gate").clone()
    }

    fn read_count(&self) -> usize {
        self.reads.lock().expect("read gate").len()
    }

    fn reads_since(&self, watermark: usize) -> Vec<PathBuf> {
        self.reads().split_off(watermark.min(self.read_count()))
    }

    fn record(&self, path: &Path) -> Result<(), InputError> {
        // Push under the guard's own statement, so the lock is released before
        // any panic below: a caught panic must not poison the read gate.
        self.reads
            .lock()
            .expect("read gate")
            .push(path.to_path_buf());
        if self.armed.load(Ordering::SeqCst) {
            panic!(
                "R1-NO-QUERY-IO violated: the query path performed a provider read of {}",
                path.display()
            );
        }
        if self.frozen.load(Ordering::SeqCst) {
            Err(InputError::unreadable(
                path,
                "the frozen provider refuses query-time reads",
            ))
        } else {
            Ok(())
        }
    }
}

impl LoaderIo for GatedDisk {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.record(file)?;
        self.disk.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.record(dir)?;
        self.disk.read_dir_page(dir, limit, after)
    }
}

fn project(oh_modules: Option<&str>) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: oh_modules.map(PathBuf::from).into_iter().collect(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "r1-no-query-io".to_string(),
    })
}

/// The disk every fixture starts from: the main file, its relative target, an
/// installed package, an SDK declaration, one unpreloaded file and a file with
/// a non-ASCII import anchor.
fn fixture_disk() -> Arc<GatedDisk> {
    let disk = Arc::new(GatedDisk::new());
    disk.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .add_file(LATE, LATE_TEXT)
        .add_file(SUB_MOD, "export const mod = 1;\n")
        .add_file(UTF16, UTF16_TEXT)
        .add_file(format!("{PKG}/index.ets"), "export const packed = 1;\n")
        .add_file(SDK_DECL, "export declare const ability: number;\n");
    disk
}

// divergence: same signature as arkts_lsp_test_support::snapshot::host_with, but the body means something the shared one must not.
/// A host over `disk` whose SDK index was built from the same disk (the SDK
/// model is a project-load input, never a query read).
fn host_with(disk: &Arc<GatedDisk>, project: Arc<ProjectModel>) -> AnalysisHost {
    let sdk = Arc::new(SdkModel::load(disk.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.resolve_package("@ohos.ability").is_some(),
        "the fixture SDK declares the imported package"
    );
    let loader_io: Arc<dyn LoaderIo> = disk.clone();
    AnalysisHost::with_loader_io(project, sdk, loader_io)
}

/// Open `path` and return its URI.
fn open(host: &mut AnalysisHost, path: &str, text: &str) -> String {
    let uri = uri(path);
    host.open(Document::from_path(uri.clone(), Path::new(path), 1, text));
    uri
}

/// The resolution stage applied to `path`, exactly as the pipeline applies it.
fn stage(snapshot: &AnalysisSnapshot, path: &str) -> Vec<Diagnostic> {
    let uri = uri(path);
    let config = snapshot.parse_config_for_uri(&uri).expect("parse config");
    let text = snapshot.text_for_path(Path::new(path)).expect("input text");
    let parsed = parse_with_config(&text, config);
    stages::resolution_diagnostics(snapshot, &uri, &parsed.module)
}

fn pipeline_codes(snapshot: &AnalysisSnapshot, path: &str) -> Vec<u32> {
    codes(&internal_diagnostics(snapshot, &uri(path)))
}

/// The package index and one resolution over the *pure* frozen inputs (no
/// provider layer at all): what the stage must agree with once the loader has
/// published everything.
fn pure_inputs_resolution(
    snapshot: &AnalysisSnapshot,
    specifier: &str,
) -> Result<ImportResolution, String> {
    let inputs = snapshot.inputs();
    let packages = PackageIndex::scan_from(inputs, &[PathBuf::from(OH_MODULES)]);
    resolve_import_in(
        inputs,
        &snapshot.project,
        &snapshot.sdk,
        &packages,
        specifier,
        Path::new(MAIN),
        TextRange::empty(0u32.into()),
    )
    .map_err(|error| error.message)
}

/// One diagnostic per line: `code|severity|utf16 range|message`, in pipeline
/// order. Two runs of the same snapshot must project byte-identically.
fn lsp_projection(snapshot: &AnalysisSnapshot, path: &str) -> Vec<String> {
    let uri = uri(path);
    let document = snapshot.document(&uri).expect("open document");
    internal_diagnostics(snapshot, &uri)
        .into_iter()
        .map(|diagnostic| {
            let lsp = to_lsp_diagnostic(document, &diagnostic);
            format!(
                "{}|{:?}|{}:{}..{}:{}|{}",
                lsp.code
                    .as_ref()
                    .map(|code| format!("{code:?}"))
                    .unwrap_or_else(|| "-".to_string()),
                diagnostic.severity,
                lsp.range.start.line,
                lsp.range.start.character,
                lsp.range.end.line,
                lsp.range.end.character,
                lsp.message
            )
        })
        .collect()
}

/// An input transaction that records published absences; `kind` is `"file"`
/// or `"dir"`.
fn absences(entries: &[(&str, &str)]) -> InputTransaction {
    let mut transaction = InputTransaction::new();
    for (kind, path) in entries {
        match *kind {
            "file" => transaction.set_absent_file(*path),
            "dir" => transaction.set_absent_dir(*path),
            other => panic!("unknown absence kind {other}"),
        };
    }
    transaction
}

/// Run each named query with the provider armed to panic on any read, and
/// return `(name, attempted paths)` for every query that reached it. A query
/// that panics on the armed provider is an offender too, so a swallowed read
/// error cannot look like a clean query.
fn armed_offenders(disk: &GatedDisk, probes: &[(&str, &dyn Fn())]) -> Vec<(String, Vec<PathBuf>)> {
    let mut offenders = Vec::new();
    for (name, body) in probes {
        let watermark = disk.arm();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(*body));
        let attempts = disk.reads_since(watermark);
        if outcome.is_err() || !attempts.is_empty() {
            offenders.push(((*name).to_string(), attempts));
        }
    }
    offenders
}

// ---------------------------------------------------------------- success

/// The acceptance test: with the closure preloaded, the stage answers every
/// ladder from the snapshot's frozen inputs, the answer agrees with the pure
/// resolver over those inputs, and no read reaches the provider — while the
/// provider is frozen to make a stray read impossible to hide.
#[test]
fn resolution_diagnostics_answers_from_frozen_inputs_without_touching_the_provider() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(
        !report.truncated,
        "the fixture preload is complete: {report:?}"
    );
    open(&mut host, MAIN, MAIN_TEXT);
    disk.freeze();

    let snapshot = host.snapshot();
    let inputs = snapshot.inputs();
    for dir in [ETS, OH_MODULES, PKG] {
        assert!(
            inputs.dir(Path::new(dir)).is_some(),
            "the load published the {dir} listing"
        );
    }
    assert!(inputs.file(Path::new(MAIN)).is_some(), "and the file texts");
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a fresh snapshot has read nothing"
    );

    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    assert_eq!(
        diagnostics,
        Vec::new(),
        "every specifier resolves: {:?}",
        codes(&diagnostics)
    );

    // The stage is a pure projection of the frozen inputs: the same three
    // specifiers resolve through a view with no provider layer at all.
    assert_eq!(
        pure_inputs_resolution(&snapshot, "./lib"),
        Ok(ImportResolution::Found(vec![ModuleTarget::File(
            PathBuf::from(LIB)
        )]))
    );
    assert_eq!(
        pure_inputs_resolution(&snapshot, "some-lib"),
        Ok(ImportResolution::Found(vec![ModuleTarget::Directory(
            PathBuf::from(PKG)
        )]))
    );
    assert_eq!(
        pure_inputs_resolution(&snapshot, "@ohos.ability"),
        Ok(ImportResolution::Found(vec![ModuleTarget::File(
            PathBuf::from(SDK_DECL)
        )]))
    );

    // ... and it reached no provider: the frozen disk would have refused.
    assert_eq!(
        disk.reads_since(watermark),
        Vec::<PathBuf>::new(),
        "the query reached the provider"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// The same snapshot answers the same bytes however often it is asked, at the
/// stage and at the LSP boundary, with zero provider reads throughout.
#[test]
fn repeated_diagnostics_pipeline_queries_on_one_snapshot_are_identical_and_read_nothing() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, MAIN_TEXT);
    disk.freeze();

    let snapshot = host.snapshot();
    let watermark = disk.read_count();
    let first = stage(&snapshot, MAIN);
    let second = stage(&snapshot, MAIN);
    assert_eq!(first, second, "a repeated stage query repeats its answer");

    let (id_first, lsp_first) = document_diagnostics(&snapshot, &uri(MAIN), None);
    let (id_second, lsp_second) = document_diagnostics(&snapshot, &uri(MAIN), Some("stale"));
    assert_eq!(id_first, id_second);
    assert_eq!(
        serde_json::to_string(&lsp_first).expect("LSP JSON"),
        serde_json::to_string(&lsp_second).expect("LSP JSON"),
        "byte-identical LSP diagnostics on one snapshot"
    );

    assert_eq!(
        disk.reads_since(watermark),
        Vec::<PathBuf>::new(),
        "four queries, no provider read"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// The whole diagnostic pipeline, and the pure resolver's precondition, run on
/// a fully preloaded snapshot with a provider that **panics on any read**. A
/// panic fails this test, so passing is only possible if nothing read.
#[test]
fn a_preloaded_snapshot_answers_with_a_provider_that_panics_on_any_read() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(
        !report.truncated,
        "the fixture preload is complete: {report:?}"
    );
    open(&mut host, MAIN, MAIN_TEXT);
    let snapshot = host.snapshot();

    // The frozen inputs alone must already answer every specifier, otherwise
    // "the query answers from inputs" could not be observed at all.
    for specifier in ["./lib", "some-lib", "@ohos.ability"] {
        let verdict = pure_inputs_resolution(&snapshot, specifier);
        assert!(
            matches!(verdict, Ok(ImportResolution::Found(_))),
            "the frozen inputs alone must resolve {specifier}: {verdict:?}"
        );
    }

    let watermark = disk.arm();
    let first = internal_diagnostics(&snapshot, &uri(MAIN));
    let first_projection = lsp_projection(&snapshot, MAIN);
    let second = internal_diagnostics(&snapshot, &uri(MAIN));
    let second_projection = lsp_projection(&snapshot, MAIN);
    let stage_first = stage(&snapshot, MAIN);
    let stage_second = stage(&snapshot, MAIN);

    assert_eq!(first, second, "repeating the query repeats the answer");
    assert_eq!(
        first_projection, second_projection,
        "byte-identical LSP projection"
    );
    assert_eq!(stage_first, stage_second, "the stage repeats identically");
    assert!(
        disk.reads_since(watermark).is_empty(),
        "the armed provider was never reached: {:?}",
        disk.reads_since(watermark)
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the snapshot's own counter agrees"
    );
}

/// Every query kind — the resolution stage, the whole diagnostic pipeline and
/// each feature query — on a fully preloaded SDK fixture whose provider panics
/// on any read. Zero reads alone would also hold for a query that silently
/// answers nothing, so the test additionally re-runs the same queries and
/// asserts their answers are the real ones (a definition into the SDK
/// declaration, >=2 references, a rename plan, ...). A future regression that
/// "fixes" the reads by dropping the answer fails here.
#[test]
fn every_query_answers_a_preloaded_sdk_fixture_without_touching_the_provider() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(LATE)]);
    // The non-vacuity pass below renames a cross-file symbol, which the rename
    // safety rule refuses without a complete project input table.
    host.preload_project();
    assert!(
        host.project_inputs_complete(),
        "the preload enumerates the fixture's check targets: {:?}",
        host.input_completeness()
    );
    let main = open(&mut host, MAIN, MAIN_TEXT);
    open(&mut host, LATE, LATE_TEXT);
    host.change(
        &main,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: format!("{MAIN_TEXT}\nconst other = helper;\n"),
        }],
    )
    .expect("edit");
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload published every input this probe needs"
    );
    let helper = position_of(MAIN_TEXT, "helper", 0);
    let total = position_of(MAIN_TEXT, "total", 0);

    let offenders = armed_offenders(
        &disk,
        &[
            ("internal_diagnostics", &|| {
                let _ = internal_diagnostics(&snapshot, &main);
            }),
            ("resolution_stage_main", &|| {
                let _ = stage(&snapshot, MAIN);
            }),
            ("resolution_stage_late", &|| {
                let _ = stage(&snapshot, LATE);
            }),
            ("definition", &|| {
                let _ = definition(&snapshot, &main, helper);
            }),
            ("definitions", &|| {
                let _ = definitions(&snapshot, &main, helper);
            }),
            ("references", &|| {
                let _ = references(&snapshot, &main, helper, true);
            }),
            ("hover", &|| {
                let _ = hover(&snapshot, &main, helper);
            }),
            ("completion", &|| {
                let _ = completion(&snapshot, &main, total);
            }),
            ("code_actions", &|| {
                let _ = code_actions(
                    &snapshot,
                    &main,
                    line_range(total.line, total.character, total.character + 5),
                    None,
                );
            }),
            ("rename", &|| {
                let _ = rename(&snapshot, &main, helper, "renamed");
            }),
            ("document_highlight", &|| {
                let _ = document_highlight(&snapshot, &main, helper);
            }),
            ("document_symbols", &|| {
                let _ = document_symbols(&snapshot, &main);
            }),
            ("folding_ranges", &|| {
                let _ = folding_ranges(&snapshot, &main);
            }),
            ("signature_help", &|| {
                let _ = signature_help(&snapshot, &main, total);
            }),
            // The project's **closed** check targets, not just the open
            // buffers: the workspace pull reads each target's text, parse
            // config and per-file revision from the frozen inputs, so a plan of
            // published files is as IO-free as the single-document queries
            // above.
            ("workspace_report_once", &|| {
                let report = workspace_report_once(
                    &snapshot,
                    &[PathBuf::from(MAIN), PathBuf::from(LATE)],
                    &[],
                );
                assert_eq!(
                    report.reports.len(),
                    2,
                    "the workspace pull answers every closed project target"
                );
            }),
        ],
    );

    assert!(
        offenders.is_empty(),
        "no query may read once the SDK declaration entry is frozen: {offenders:?}"
    );

    // The non-vacuity half: the same queries really answer, so "no reads" is
    // not the sound of an empty result. The provider stays armed throughout.
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the armed probes left the counter at zero"
    );
    let resolved = definition(&snapshot, &main, helper).expect("definition into the helper");
    assert_eq!(resolved.uri, uri(LIB).parse().expect("uri"));
    assert!(
        references(&snapshot, &main, helper, true).len() >= 2,
        "the declaration and its use"
    );
    assert!(hover(&snapshot, &main, helper).is_some());
    assert!(
        rename(&snapshot, &main, helper, "renamed")
            .expect("valid name")
            .is_some(),
        "the cross-file rename still produces a plan"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the answer pass reads nothing either"
    );
}

/// The clean variant — with no SDK specifier in the document, the same query
/// set must not touch the provider at all. This isolates the SDK declaration
/// probe from every other read on the query path.
#[test]
fn without_an_sdk_import_no_query_reaches_the_provider() {
    let disk = fixture_disk();
    disk.add_file(MAIN, MAIN_NO_SDK_TEXT);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let main = open(&mut host, MAIN, MAIN_NO_SDK_TEXT);
    let snapshot = host.snapshot();
    let helper = position_of(MAIN_NO_SDK_TEXT, "helper", 0);
    let total = position_of(MAIN_NO_SDK_TEXT, "total", 0);

    let offenders = armed_offenders(
        &disk,
        &[
            ("internal_diagnostics", &|| {
                let _ = internal_diagnostics(&snapshot, &main);
            }),
            ("definition", &|| {
                let _ = definition(&snapshot, &main, helper);
            }),
            ("references", &|| {
                let _ = references(&snapshot, &main, helper, true);
            }),
            ("hover", &|| {
                let _ = hover(&snapshot, &main, helper);
            }),
            ("completion", &|| {
                let _ = completion(&snapshot, &main, total);
            }),
            ("code_actions", &|| {
                let _ = code_actions(
                    &snapshot,
                    &main,
                    line_range(total.line, total.character, total.character + 5),
                    None,
                );
            }),
            ("document_highlight", &|| {
                let _ = document_highlight(&snapshot, &main, helper);
            }),
            ("document_symbols", &|| {
                let _ = document_symbols(&snapshot, &main);
            }),
            ("folding_ranges", &|| {
                let _ = folding_ranges(&snapshot, &main);
            }),
            ("signature_help", &|| {
                let _ = signature_help(&snapshot, &main, total);
            }),
        ],
    );
    assert!(
        offenders.is_empty(),
        "queries that read the provider: {offenders:?}"
    );
}

// --------------------------------------------------------------- boundary

/// A frozen *absence* is an answer too: the load probed `./gone`, published
/// the negative result, and the stage reports 4002 from the inputs alone.
#[test]
fn a_published_absence_is_answered_without_a_provider_round_trip() {
    let disk = fixture_disk();
    disk.add_file(MAIN, GONE_TEXT);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, GONE_TEXT);
    disk.freeze();

    let snapshot = host.snapshot();
    assert!(
        snapshot
            .inputs()
            .is_absent_file(Path::new(&format!("{ETS}/gone"))),
        "the ladder candidate is a published absent input"
    );
    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    assert_eq!(codes(&diagnostics), vec![4002]);
    assert_eq!(disk.reads_since(watermark), Vec::<PathBuf>::new());
    assert_eq!(snapshot.provider_reads(), 0);
}

/// The `oh_modules` root the load probed and found absent is authoritative:
/// the bare specifier is 4001 *because the snapshot says so*, decided without
/// any provider read.
///
/// This is the semantics a filesystem-rebuilding stage cannot have: it would
/// answer from live disk state no input revision describes, so the same
/// snapshot could drift from its own inputs. Answering from the frozen absence
/// keeps the snapshot authoritative.
#[test]
fn a_published_absent_package_root_is_authoritative() {
    let disk = fixture_disk();
    // The provider does not know the package root at all: the load's package
    // scan probes it and the transaction publishes the negative answer.
    disk.remove(OH_MODULES);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, MAIN_TEXT);
    disk.freeze();

    let snapshot = host.snapshot();
    assert!(snapshot.inputs().is_absent_dir(Path::new(OH_MODULES)));
    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    assert!(
        codes(&diagnostics).contains(&4001),
        "the absent package root answers the bare specifier: {:?}",
        codes(&diagnostics)
    );
    assert_eq!(
        disk.reads_since(watermark),
        Vec::<PathBuf>::new(),
        "the absent input is an answer, not a re-probe"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// A published **absent directory** is authoritative even though the real disk
/// still holds the package, and the stage answers 4001 with an *armed*
/// provider. This separates "closed from frozen inputs" from "a lazy read that
/// happened to agree".
#[test]
fn a_published_absent_directory_keeps_4001_authoritative_with_an_armed_provider() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, MAIN_TEXT);
    host.apply(absences(&[("dir", OH_MODULES)]));
    let snapshot = host.snapshot();
    assert!(snapshot.inputs().is_absent_dir(Path::new(OH_MODULES)));
    assert!(
        disk.disk
            .read_dir(Path::new(OH_MODULES), DEFAULT_DIR_ENTRY_LIMIT)
            .is_ok(),
        "the real disk still holds the package directory"
    );

    let watermark = disk.arm();
    let diagnostics = stage(&snapshot, MAIN);
    assert_eq!(
        codes(&diagnostics),
        vec![4001],
        "the package absence is authoritative: {diagnostics:?}"
    );
    assert!(
        disk.reads_since(watermark).is_empty(),
        "no provider round trip after a published absence"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// A path published as an absent file answers its *own* directory probe from
/// the frozen inputs, so the `./ghost` ladder never asks the provider to list
/// `ghost.ets` for the `ghost.ets/index.*` candidates. The assertion is the
/// strong one — zero provider attempts under an armed provider *and* the
/// frozen answer — not "one read is fine".
#[test]
fn a_published_absent_file_answers_its_directory_probe_from_inputs() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    let main = open(&mut host, MAIN, MAIN_TEXT);
    host.change(
        &main,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: MAIN_TEXT.replace("./lib", "./ghost"),
        }],
    )
    .expect("edit");
    host.apply(absences(&[("file", GHOST)]));
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().is_absent_file(Path::new(GHOST)),
        "the absence is published"
    );

    let watermark = disk.arm();
    let diagnostics = stage(&snapshot, MAIN);
    let attempts = disk.reads_since(watermark);
    assert!(
        attempts.is_empty(),
        "the published absence answers the directory probe: {attempts:?}"
    );
    assert_eq!(
        codes(&diagnostics),
        vec![4002],
        "and the ladder still reports the missing relative import: {diagnostics:?}"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// The absent-file rule's boundary, measured: a published absent file answers
/// the directory probe about `p` itself and nothing more. It does not withdraw
/// the parent (its listing is still a real provider question), and — while no
/// listing of the parent is published — it does not withdraw the subtree below
/// `p` (`p/index.ets` is still a real question). When the parent listing *is*
/// published and does not hold `p`, that listing is what withdraws the subtree;
/// the absent-file record itself never does.
#[test]
fn an_absent_file_answers_only_its_own_probe_and_withdraws_no_subtree() {
    // (a) No listing of the parent is published: the absent-file record answers
    // `p` itself, and everything else still reaches the provider.
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.apply(absences(&[("file", GHOST)]));
    let snapshot = host.snapshot();
    {
        let view = snapshot.input_view();
        assert_eq!(
            view.answer_dir(Path::new(GHOST)),
            DirAnswer::Missing,
            "the absent file's own directory probe is answered from inputs"
        );
        assert_eq!(
            snapshot.provider_reads(),
            0,
            "without touching the provider"
        );
        assert!(
            matches!(view.answer_dir(Path::new(ETS)), DirAnswer::Listed(_)),
            "the parent is not withdrawn: its listing is still a real question"
        );
        let after_parent = snapshot.provider_reads();
        assert!(after_parent > 0, "the parent listing reached the provider");
        assert!(
            matches!(
                view.answer_dir(Path::new(GHOST_CHILD)),
                DirAnswer::Listed(_) | DirAnswer::Missing | DirAnswer::Unavailable(_)
            ),
            "the subtree below the absent file is a real question too"
        );
        let after_child = snapshot.provider_reads();
        assert!(
            after_child > after_parent,
            "the subtree probe reached the provider: {after_parent} -> {after_child}"
        );
    }

    // (b) The parent listing is published and does not hold `p`: the *listing*
    // (not the absent-file record) answers both `p` and its subtree, with no
    // read at all.
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    host.apply(absences(&[("file", GHOST)]));
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().dir(Path::new(ETS)).is_some(),
        "the preload published the parent listing"
    );
    {
        let view = snapshot.input_view();
        let before = snapshot.provider_reads();
        assert_eq!(view.answer_dir(Path::new(GHOST)), DirAnswer::Missing);
        assert_eq!(view.answer_dir(Path::new(GHOST_CHILD)), DirAnswer::Missing);
        assert_eq!(
            snapshot.provider_reads(),
            before,
            "the published listing answers both probes"
        );
    }

    // (c) A published file always wins over an absence for the same path, and
    // the file's own directory probe stays "not a directory".
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.apply(absences(&[("file", GHOST)]));
    let mut publish_file = InputTransaction::new();
    publish_file.set_file(
        GHOST,
        Arc::from("export const ghost = 1;\n"),
        None,
        Some(LanguageKind::ArkTs),
    );
    host.apply(publish_file);
    let snapshot = host.snapshot();
    {
        let view = snapshot.input_view();
        assert!(
            !snapshot.inputs().is_absent_file(Path::new(GHOST)),
            "the published file replaces the absence"
        );
        assert_eq!(
            view.text(Path::new(GHOST)).as_deref(),
            Some("export const ghost = 1;\n"),
            "the file text is served"
        );
        assert_eq!(
            view.answer_dir(Path::new(GHOST)),
            DirAnswer::Missing,
            "a file is not a directory"
        );
        assert_eq!(snapshot.provider_reads(), 0);
    }
}

/// An input the snapshot has not published is a *real, counted* miss, not a
/// fabricated "not found" and not a silent skip: the stage reads through the
/// layered view, `provider_reads` moves, and the answer is the one the
/// resolution ladder gives for a tree it could not read (4002 here, because
/// the fixture's provider is frozen).
#[test]
fn an_unpublished_input_is_a_counted_provider_miss() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    // Nothing is preloaded: the editor opened a file the server never read.
    open(&mut host, LATE, LATE_TEXT);
    disk.freeze();

    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().dir(Path::new(SUB)).is_none(),
        "the directory under test is unpublished"
    );
    let diagnostics = stage(&snapshot, LATE);
    assert_eq!(codes(&diagnostics), vec![4002]);
    assert!(
        snapshot.provider_reads() > 0,
        "the miss went through the snapshot's provider, so it is counted"
    );
    assert!(
        disk.reads().contains(&PathBuf::from(SUB)),
        "the ladder really probed the unpublished directory: {:?}",
        disk.reads()
    );
}

/// The diagnostics stage's dependency fallback is **lazy and narrow** (issue
///  review, finding 8): it derives a provider-backed set only when a
/// *bare* specifier misses against a frozen set from an incomplete load. A
/// relative-only file, and any file of a complete load, pays no dependency
/// read at all.
#[test]
fn the_dependency_fallback_is_lazy_and_only_for_bare_misses_of_incomplete_loads() {
    fn dependency_reads(reads: &[PathBuf]) -> usize {
        reads
            .iter()
            .filter(|path| {
                path.components()
                    .any(|component| component.as_os_str() == "oh_modules")
            })
            .count()
    }

    // 1. Incomplete (no load attempted): the bare import misses the empty
    //    frozen set, the fallback reads the provider, the import resolves.
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    open(&mut host, MAIN, MAIN_TEXT);
    let snapshot = host.snapshot();
    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    assert_eq!(
        codes(&diagnostics),
        Vec::<u32>::new(),
        "the bare import resolves through the fallback: {diagnostics:?}"
    );
    assert!(
        snapshot.provider_reads() >= 1,
        "the fallback's read is counted, not hidden"
    );
    assert!(
        dependency_reads(&disk.reads_since(watermark)) >= 1,
        "the fallback read the install facts: {:?}",
        disk.reads_since(watermark)
    );

    // 2. The same stage over a relative-only file consults no dependency fact:
    //    the fallback is triggered by a bare miss, never by a relative import.
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    open(
        &mut host,
        LATE,
        "import { lib } from './lib';\n\nexport const late = lib;\n",
    );
    let snapshot = host.snapshot();
    let watermark = disk.read_count();
    let relative_only = stage(&snapshot, LATE);
    assert!(
        relative_only.iter().all(|diagnostic| diagnostic.code
            != arkts_lsp::analysis::diagnostics::DiagnosticCode::ResolutionModuleNotFound),
        "no bare specifier, no dependency fallback: {relative_only:?}"
    );
    assert_eq!(
        dependency_reads(&disk.reads_since(watermark)),
        0,
        "a relative-only file never triggers the dependency fallback: {:?}",
        disk.reads_since(watermark)
    );

    // 3. A complete load reads no dependency fact for a relative-only stage:
    //    the fallback requires an incomplete load.
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.preload_project();
    open(
        &mut host,
        MAIN,
        "import { lib } from './lib';\n\nexport const value = lib;\n",
    );
    let snapshot = host.snapshot();
    let before = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    assert!(
        codes(&diagnostics).is_empty(),
        "the relative import resolves from the frozen inputs: {diagnostics:?}"
    );
    assert_eq!(
        dependency_reads(&disk.reads_since(before)),
        0,
        "a complete load never triggers the fallback: {:?}",
        disk.reads_since(before)
    );
}

/// A miss is not fabricated into a diagnostic: nothing is preloaded (the
/// editor opened a document the server never read) and the real files exist.
/// Every ladder must therefore read the provider and answer from it: the
/// report is *empty*, no 4001/4002 appears, and the reads are counted.
#[test]
fn a_miss_reads_the_real_provider_and_invents_no_diagnostic() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    // No load: every input is unpublished.
    open(&mut host, MAIN, MAIN_TEXT);
    let snapshot = host.snapshot();
    assert_eq!(snapshot.provider_reads(), 0, "the snapshot starts cold");
    assert!(
        snapshot.inputs().dir(Path::new(ETS)).is_none(),
        "no directory was published"
    );

    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    let reads = disk.reads_since(watermark);

    assert_eq!(
        codes(&diagnostics),
        Vec::<u32>::new(),
        "the real disk resolves every import: a miss reads it, and no 4001/4002 \
         may be invented; reads: {reads:?}"
    );
    assert!(
        snapshot.provider_reads() >= 2,
        "the miss went through the snapshot's provider and is counted: {}",
        snapshot.provider_reads()
    );
    for expected in [ETS, OH_MODULES] {
        assert!(
            reads.iter().any(|path| path == Path::new(expected)),
            "the ladder asked for {expected}: {reads:?}"
        );
    }
}

/// An unlistable directory is reported, never silently ignored: the ladder
/// answers "not a file" for every candidate below it, the stage reports 4002,
/// and the failed read is visible in the provider count.
#[test]
fn an_unlistable_directory_is_reported_and_never_silently_ignored() {
    let disk = fixture_disk();
    disk.fail(ETS, "permission denied");
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    open(&mut host, MAIN, MAIN_TEXT);

    let snapshot = host.snapshot();
    let diagnostics = stage(&snapshot, MAIN);
    assert!(
        codes(&diagnostics).contains(&4002),
        "the unreadable parent is reported: {:?}",
        codes(&diagnostics)
    );
    assert!(
        snapshot.provider_reads() > 0,
        "the failed listing reached the provider and is counted"
    );
}

/// A tight budget publishes only the seed. The stage must still answer, and
/// every answer the view cannot give is a real, counted read rather than a
/// silent "not loaded". The disk answers, so the imports resolve and the
/// report stays empty; the reads are the evidence that the miss was visible.
#[test]
fn a_tight_budget_leaves_partial_inputs_and_the_stage_reads_through_the_miss() {
    let disk = fixture_disk();
    let budget = LoadBudget {
        max_files: 1,
        max_dirs: 1,
        max_rounds: 1,
        ..LoadBudget::default()
    };
    let mut host = host_with(&disk, project(Some(OH_MODULES))).with_load_budget(budget);
    open(&mut host, MAIN, MAIN_TEXT);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.truncated, "the budget cut the walk: {report:?}");
    let snapshot = host.snapshot();
    let published_files: Vec<PathBuf> = snapshot.inputs().file_paths().cloned().collect();
    let published_dirs: Vec<PathBuf> = snapshot.inputs().dir_paths().cloned().collect();
    assert!(
        published_files.len() < 3 || published_dirs.len() < 2,
        "the budget really left a partial table: files={published_files:?} dirs={published_dirs:?}"
    );

    let watermark = disk.read_count();
    let before = snapshot.provider_reads();
    let diagnostics = internal_diagnostics(&snapshot, &uri(MAIN));
    let after = snapshot.provider_reads();
    let reads = disk.reads_since(watermark);
    assert_eq!(
        codes(&diagnostics),
        Vec::<u32>::new(),
        "the partial table is completed by real reads, not by fabricated errors: {reads:?}"
    );
    assert!(
        after > before,
        "the answers the partial view could not give were counted: {before} -> {after}"
    );
}

/// When the disk cannot answer either, the partial input set must not be
/// reported as "all clear": the unreadable directory is a real read, and the
/// stage says what it cannot resolve with a non-empty message.
#[test]
fn a_partial_input_set_with_an_unreadable_disk_reports_rather_than_skips() {
    let disk = fixture_disk();
    disk.fail(ETS, "permission denied (chmod 111 shape)");
    let budget = LoadBudget {
        max_files: 1,
        max_dirs: 1,
        max_rounds: 1,
        ..LoadBudget::default()
    };
    let mut host = host_with(&disk, project(Some(OH_MODULES))).with_load_budget(budget);
    open(&mut host, MAIN, MAIN_TEXT);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.truncated, "the budget cut the walk: {report:?}");
    let snapshot = host.snapshot();

    let before = snapshot.provider_reads();
    let diagnostics = internal_diagnostics(&snapshot, &uri(MAIN));
    let after = snapshot.provider_reads();
    let report_codes = codes(&diagnostics);
    assert!(
        report_codes.contains(&4001) || report_codes.contains(&4002),
        "an unreadable parent must surface as an unresolved import: {diagnostics:?}"
    );
    assert!(
        after > before,
        "the failed reads are counted: {before} -> {after}"
    );
    for diagnostic in &diagnostics {
        assert!(
            !diagnostic.message.is_empty(),
            "no empty message: {diagnostic:?}"
        );
    }
}

// ---------------------------------------------------------------- failure

/// Paths the resolver rejects before it probes anything: an import escaping
/// the project root, a file outside every module, and an unreadable provider
/// answer. None of them panics, and the first two decide without any IO.
#[test]
fn rejected_paths_are_reported_without_panicking_or_reading() {
    // An import that escapes the project root.
    let escape_text = "import { x } from './../../../../../../outside/util';\n\
                       export const total = x;\n";
    let disk = fixture_disk();
    disk.add_file(MAIN, escape_text);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, escape_text);
    disk.freeze();
    let snapshot = host.snapshot();
    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, MAIN);
    assert_eq!(codes(&diagnostics), vec![4001]);
    assert!(
        diagnostics[0].message.contains("escapes the project root"),
        "the resolver's message is preserved: {}",
        diagnostics[0].message
    );
    assert_eq!(
        disk.reads_since(watermark),
        Vec::<PathBuf>::new(),
        "a lexically rejected specifier needs no probe"
    );

    // A document outside every module source root.
    let outside = "/noio/project/entry/src/main/resources/base/element.ets";
    let outside_text = "import { x } from './other';\n";
    let disk = fixture_disk();
    disk.add_file(outside, outside_text);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(outside)]);
    open(&mut host, outside, outside_text);
    disk.freeze();
    let snapshot = host.snapshot();
    let watermark = disk.read_count();
    let diagnostics = stage(&snapshot, outside);
    assert_eq!(codes(&diagnostics), vec![4001]);
    assert!(
        diagnostics[0]
            .message
            .contains("does not belong to any module"),
        "the module-ownership error is preserved: {}",
        diagnostics[0].message
    );
    assert_eq!(
        disk.reads_since(watermark),
        Vec::<PathBuf>::new(),
        "a preloaded snapshot decides module ownership without a probe"
    );
    assert_eq!(snapshot.provider_reads(), 0);

    // An unreadable provider answer: no panic, a diagnostic, a counted read.
    let disk = fixture_disk();
    disk.fail(OH_MODULES, "permission denied");
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    open(&mut host, MAIN, MAIN_TEXT);
    let snapshot = host.snapshot();
    let diagnostics = stage(&snapshot, MAIN);
    assert!(
        codes(&diagnostics).contains(&4001),
        "the unreadable package root reports: {:?}",
        codes(&diagnostics)
    );
    assert!(snapshot.provider_reads() > 0);
}

// --------------------------------------------------------------- recovery

/// A miss stays a miss on the snapshot that saw it; a later load publishes the
/// input and the next snapshot answers correctly with zero reads.
#[test]
fn a_later_load_publishes_the_missed_input_and_the_next_snapshot_sees_it() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, LATE, LATE_TEXT);
    disk.freeze();

    let missed = host.snapshot();
    assert_eq!(codes(&stage(&missed, LATE)), vec![4002]);
    assert!(missed.provider_reads() > 0, "the miss is counted");
    assert!(
        missed.inputs().dir(Path::new(SUB)).is_none(),
        "the miss published no input"
    );

    // The next load reads the previously missed file and directory.
    disk.thaw();
    let report = host.load_reachable(&[PathBuf::from(LATE)]);
    assert_eq!(report.files, 2, "late and sub/mod");
    assert!(!report.truncated);
    disk.freeze();

    let recovered = host.snapshot();
    assert!(
        recovered.inputs().dir(Path::new(SUB)).is_some(),
        "the listing is an input now"
    );
    assert!(recovered.inputs().file(Path::new(SUB_MOD)).is_some());
    let watermark = disk.read_count();
    let diagnostics = stage(&recovered, LATE);
    assert_eq!(
        diagnostics,
        Vec::new(),
        "the recovered snapshot resolves: {:?}",
        codes(&diagnostics)
    );
    assert_eq!(recovered.provider_reads(), 0);
    assert_eq!(disk.reads_since(watermark), Vec::<PathBuf>::new());
    // The earlier snapshot keeps the answer it captured: inputs are frozen.
    assert_eq!(codes(&stage(&missed, LATE)), vec![4002]);
}

/// A missing target that is later created is picked up the same way, through
/// the negative input the first load published.
#[test]
fn a_created_target_replaces_the_published_absence_on_the_next_load() {
    let text = GONE_TEXT;
    let disk = fixture_disk();
    disk.add_file(MAIN, text);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, text);
    let before = host.snapshot();
    assert_eq!(codes(&stage(&before, MAIN)), vec![4002]);

    disk.add_file(format!("{ETS}/gone.ets"), "export const gone = 1;\n");
    host.load_reachable(&[PathBuf::from(MAIN)]);
    disk.freeze();
    let after = host.snapshot();
    assert!(
        after
            .inputs()
            .file(Path::new(&format!("{ETS}/gone.ets")))
            .is_some(),
        "the new target is an input"
    );
    assert!(
        !after
            .inputs()
            .is_absent_file(Path::new(&format!("{ETS}/gone.ets"))),
        "the file the load read is not recorded as absent"
    );
    let watermark = disk.read_count();
    assert_eq!(codes(&stage(&after, MAIN)), Vec::<u32>::new());
    assert_eq!(disk.reads_since(watermark), Vec::<PathBuf>::new());
    assert_eq!(after.provider_reads(), 0);
}

// ----------------------------------------------------------------- ranges

/// The byte-range -> UTF-16 conversion is unaffected: the 4002 anchor is the
/// import statement, whose span contains a multi-byte comment, and the LSP
/// range is the UTF-16 one (never the byte offset).
#[test]
fn a_diagnostic_anchor_inside_non_ascii_text_keeps_its_utf16_range() {
    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(UTF16)]);
    open(&mut host, UTF16, UTF16_TEXT);
    disk.freeze();

    let snapshot = host.snapshot();
    let diagnostics = stage(&snapshot, UTF16);
    let resolution = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 4002)
        .expect("the missing target is reported");
    let bytes = resolution.range;
    let anchored = &UTF16_TEXT[usize::from(bytes.start())..usize::from(bytes.end())];
    assert!(
        !anchored.is_ascii(),
        "the fixture discriminates byte offsets from UTF-16 columns: {anchored:?}"
    );

    let document = snapshot.document(&uri(UTF16)).expect("open document");
    let lsp = to_lsp_diagnostic(document, resolution);
    assert_eq!(
        lsp.range,
        utf16_range(UTF16_TEXT, bytes.start().into(), bytes.end().into()),
        "the published range is the UTF-16 one"
    );
    // The naive byte column would have been wrong: the assertion above is not
    // vacuous.
    let line_start = UTF16_TEXT[..usize::from(bytes.start())]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    assert_ne!(
        lsp.range.end.character,
        (usize::from(bytes.end()) - line_start) as u32,
        "a byte column would differ from the UTF-16 column here"
    );

    // The whole pipeline keeps the same anchor (4002 included).
    let pipeline = pipeline_codes(&snapshot, UTF16);
    assert!(pipeline.contains(&4002), "{pipeline:?}");
    assert_eq!(snapshot.provider_reads(), 0);
}

/// Independent byte-range -> LSP-range conversion, for cross-checking.
fn utf16_range(text: &str, start: usize, end: usize) -> lsp_types::Range {
    fn position(text: &str, offset: usize) -> lsp_types::Position {
        let line = text[..offset].matches('\n').count() as u32;
        let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
        lsp_types::Position {
            line,
            character: text[line_start..offset].encode_utf16().count() as u32,
        }
    }
    lsp_types::Range {
        start: position(text, start),
        end: position(text, end),
    }
}

// ------------------------------------------------------ LSP request path

/// A deterministic corpus over one preloaded snapshot: the healthy lanes carry
/// no resolution diagnostics, the published broken document carries a relative
/// miss (4002), a bare miss (4001) and two restriction reports (6001) with
/// their UTF-16 ranges, and repeating the whole projection repeats it byte for
/// byte with zero provider reads.
#[test]
fn the_resolution_corpus_is_deterministic_and_free_of_fabricated_errors() {
    let disk = fixture_disk();
    disk.add_file(BROKEN, BROKEN_TEXT);
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[
        PathBuf::from(MAIN),
        PathBuf::from(LATE),
        PathBuf::from(BROKEN),
    ]);
    open(&mut host, MAIN, MAIN_TEXT);
    open(&mut host, LATE, LATE_TEXT);
    open(&mut host, BROKEN, BROKEN_TEXT);
    let snapshot = host.snapshot();

    let mut corpus = Vec::new();
    for path in [MAIN, LATE, BROKEN] {
        corpus.push(format!("== {path}"));
        corpus.extend(lsp_projection(&snapshot, path));
    }
    let mut again = Vec::new();
    for path in [MAIN, LATE, BROKEN] {
        again.push(format!("== {path}"));
        again.extend(lsp_projection(&snapshot, path));
    }
    assert_eq!(corpus, again, "the corpus is deterministic");

    assert!(
        pipeline_codes(&snapshot, MAIN).is_empty(),
        "main.ets resolves ./lib, some-lib and @ohos.ability: {:?}",
        lsp_projection(&snapshot, MAIN)
    );
    assert!(
        pipeline_codes(&snapshot, LATE).is_empty(),
        "late.ets resolves ./sub/mod from the preloaded closure: {:?}",
        lsp_projection(&snapshot, LATE)
    );
    let broken_codes = pipeline_codes(&snapshot, BROKEN);
    assert_eq!(
        broken_codes,
        vec![4002, 4001, 6001, 6001],
        "the broken lane really produces the resolution and restriction diagnostics: {:?}",
        lsp_projection(&snapshot, BROKEN)
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the preload published everything, including the misses"
    );
}

// ------------------------------------------------------------------ paths

/// `text::path_to_uri` consults the process current directory for a *relative*
/// path, while the snapshot's path-keyed APIs are keyed by absolute paths and
/// reject the relative spelling outright. A relative path therefore cannot
/// even become a query input, which is what keeps the query path off the
/// current directory.
#[test]
fn a_relative_path_never_reaches_the_query_apis() {
    // The observable probe: a relative path resolves against the process cwd.
    let relative_uri = path_to_uri(Path::new("main.ets"));
    let cwd_uri = std::env::current_dir()
        .map(|cwd| path_to_uri(&cwd.join("main.ets")))
        .expect("cwd");
    assert_eq!(
        relative_uri, cwd_uri,
        "path_to_uri really consults std::env::current_dir() for a relative path"
    );

    let disk = fixture_disk();
    let mut host = host_with(&disk, project(Some(OH_MODULES)));
    host.load_reachable(&[PathBuf::from(MAIN)]);
    open(&mut host, MAIN, MAIN_TEXT);
    let snapshot = host.snapshot();

    // The query APIs are keyed by absolute path: the relative spelling misses.
    let relative = Path::new("main.ets");
    assert!(
        snapshot.document_by_path(relative).is_none(),
        "the overlay is keyed by absolute path"
    );
    assert!(
        snapshot.text_for_path(relative).is_none(),
        "the frozen inputs are keyed by absolute path"
    );
    assert!(
        snapshot.file_id_for_path(relative).is_none(),
        "the VFS is keyed by absolute path"
    );
    // The positive control: the absolute spelling names the fixture document,
    // the relative one names `<cwd>/main.ets` — a different file with a
    // different language/config answer, which is exactly why the query path
    // must never hand a relative path to `path_to_uri`.
    assert!(
        snapshot.parse_config_for_path(Path::new(MAIN)).is_some(),
        "the absolute fixture path has a parse config"
    );
    assert!(
        snapshot.document_by_path(Path::new(MAIN)).is_some(),
        "the absolute fixture path is the open document"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "none of the probes read the provider"
    );
}

// ------------------------------------------------------------------ audit

/// The filesystem-family tokens: a call, an import, or a process call.
const IMPURITY_TOKENS: &[&str] = &[
    "std::fs",
    "fs::",
    "File::",
    "OpenOptions",
    "std::io",
    "std::process",
    "Command::new",
    "include_str!",
    "include_bytes!",
    "read_dir(",
    ".is_file()",
    ".is_dir()",
    ".exists()",
];

/// The loader-boundary conveniences: a query must reach resolution through the
/// snapshot's [`arkts_lsp::base_db::InputView`], never by building its own
/// production-filesystem seam. The `_in`/`_from` counterparts are the pure
/// entries and are not listed (`contains_token` respects identifier
/// boundaries, so `PackageIndex::scan_from` is not a `PackageIndex::scan`).
const DETOUR_TOKENS: &[&str] = &[
    "PackageIndex::scan",
    "resolve_import",
    "package_entry",
    "SdkModel::load",
    "SdkModel::new",
    "DirCache::read",
    "SeamView::new",
    "FsLoaderIo",
];

/// `src/features/**` production code must not touch the filesystem and must
/// not reach a boundary convenience; `src/resolution/**` may contain those
/// conveniences only where they are defined or forwarded to their pure
/// counterpart.
///
/// The scan reads *code*: comments and `#[cfg(test)]` items are blanked first,
/// so prose and fixtures cannot make it pass or fail. It is lexical, and this
/// is what it can honestly claim — no production line of those directories
/// spells one of the tokens outside the recorded sites. It cannot see IO that
/// spells no token (a macro, a runtime-assembled path, a helper in another
/// module).
#[test]
fn query_path_modules_reach_neither_the_filesystem_nor_a_boundary_convenience() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut violations = Vec::new();

    for (relative, code) in production_sources(&crate_root.join("src/features")) {
        for token in IMPURITY_TOKENS.iter().chain(DETOUR_TOKENS) {
            if contains_token(&code, token) {
                violations.push(format!("src/features/{relative}: {token}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "query-path modules bypass the snapshot inputs: {violations:?}"
    );

    let mut resolution_sites: Vec<String> = Vec::new();
    for (relative, code) in production_sources(&crate_root.join("src/resolution")) {
        let relative = format!("src/resolution/{relative}");
        for line in code.lines() {
            if DETOUR_TOKENS
                .iter()
                .any(|token| contains_token(line, token))
            {
                resolution_sites.push(format!("{relative}: {}", line.trim()));
            }
        }
    }
    assert_eq!(
        resolution_sites, EXPECTED_RESOLUTION_SITES,
        "the resolution boundary conveniences moved: every entry above must be \
         a definition or a forward to the pure counterpart"
    );
}

/// Where the boundary conveniences are allowed to appear: their own module,
/// once each. `SdkModel::new` is the loader-boundary constructor; the rest are
/// the forwarding wrappers whose bodies call the `_in`/`_from` entry. The
/// cancelling SDK scan is a third forward of the same shape (it builds the
/// production seam once and then hands it to the pure `_from` entry together
/// with the caller's predicate), so it is recorded here rather than treated as
/// a new convenience.
///
/// The `imports.rs` `use` list also names
/// [`arkts_lsp::base_db::normalize_lexically`], so that line spells one more
/// imported name; the `sdk.rs` list additionally names [`DirAnswer`], the
/// three-way answer the multi-root discovery reads to tell "this declaration
/// root does not exist" from "its listing failed". The site is still a `use`
/// statement in the module that owns the forwarding wrappers, and the list has
/// to keep matching exactly: a convenience that moved, or a new one that
/// appeared, is a red test rather than a quiet loosen.
const EXPECTED_RESOLUTION_SITES: &[&str] = &[
    "src/resolution/imports.rs: use crate::base_db::{DirAnswer, FsLoaderIo, InputView, SeamView, normalize_lexically};",
    "src/resolution/imports.rs: pub fn resolve_import(",
    "src/resolution/imports.rs: &SeamView::new(&FsLoaderIo),",
    "src/resolution/imports.rs: pub fn package_entry(dir: &Path) -> Option<PathBuf> {",
    "src/resolution/imports.rs: package_entry_in(&SeamView::new(&FsLoaderIo), dir)",
    "src/resolution/mod.rs: RELATIVE_SUFFIXES, is_relative, package_entry, resolve_import, resolve_import_probed_in,",
    "src/resolution/packages.rs: use crate::base_db::{DirAnswer, DirListing, FsLoaderIo, InputView, SeamView, path_key};",
    "src/resolution/packages.rs: PackageIndex::scan_from(&SeamView::new(&FsLoaderIo), roots)",
    "src/resolution/sdk.rs: DirAnswer, DirListing, FsLoaderIo, InputView, LoaderIo, SeamView, normalize_lexically, path_key,",
    "src/resolution/sdk.rs: SdkModel::load(&FsLoaderIo, root)",
    "src/resolution/sdk.rs: SdkModel::load_from(&SeamView::new(io), root)",
    "src/resolution/sdk.rs: SdkModel::load_from_with_cancellation(&SeamView::new(io), root, cancel)",
];

/// The scanner's own contract, so the audit above cannot pass by accident:
/// test items and comments are blanked (braces in fixture strings included),
/// production code after an early test item is still scanned, and token
/// matching respects identifier boundaries.
#[test]
fn the_audit_scanner_blanks_tests_and_comments_and_matches_whole_tokens() {
    let sample = "#[cfg(test)]\nmod tests {\n    fn f() { let _ = \"}\"; let _ = '{'; }\n}\n\
                  #[cfg(all(test, debug_assertions))]\n\
                  fn debug_test() { let _ = SdkModel::load(&io, root); }\n\
                  // a comment mentioning resolve_import(\n\
                  fn production() { let _ = std::fs::read(\"x\"); }";
    let code = blank_tests_and_comments(sample);
    assert!(!code.contains("fn f"), "the test item is blanked: {code}");
    assert!(
        !code.contains("SdkModel::load"),
        "a cfg(all(test, …)) item is test-only too: {code}"
    );
    assert!(
        code.contains("fn production"),
        "production code after an early test item is still scanned: {code}"
    );
    assert!(
        !code.contains("resolve_import"),
        "comments are prose, not code: {code}"
    );

    assert!(contains_token(&code, "std::fs"));
    assert!(contains_token(
        "PackageIndex::scan(&roots)",
        "PackageIndex::scan"
    ));
    assert!(contains_token(
        "PackageIndex::scan ( &roots )",
        "PackageIndex::scan"
    ));
    assert!(
        !contains_token(
            "PackageIndex::scan_from(&view, roots)",
            "PackageIndex::scan"
        ),
        "the pure entry is not the convenience"
    );
    assert!(contains_token("resolve_import(", "resolve_import"));
    assert!(
        !contains_token("resolve_import_in(view, ..)", "resolve_import"),
        "the pure entry is not the convenience"
    );
    assert!(!contains_token("let _ = Defs::default();", "fs::"));
    assert!(!contains_token("let _ = SourceFile::cast(x);", "File::"));
}

/// Every `.rs` file below `dir`, as `(crate-relative path, blanked code)`.
fn production_sources(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for path in rust_sources(dir) {
        let relative = path
            .strip_prefix(dir)
            .expect("crate-relative")
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(&path).expect("source file");
        out.push((relative, blank_tests_and_comments(&text)));
    }
    out
}

fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("source directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                stack.push(entry);
            } else if entry.extension().is_some_and(|extension| extension == "rs") {
                out.push(entry);
            }
        }
    }
    out.sort();
    out
}

/// The source with every comment and every test-only `cfg` item blanked out;
/// newlines are kept so the result can still be read line by line. Test-only
/// means `#[cfg(test)]` and the debug-test spelling
/// `#[cfg(all(test, debug_assertions))]` used by source modules.
///
/// Strings, char literals, raw strings and comments are skipped while brace
/// matching, so a brace inside a fixture string does not end a test item
/// early. The matcher is lexical: braces produced by a macro are not modelled.
fn blank_tests_and_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(attribute) = ["#[cfg(test)]", "#[cfg(all(test, debug_assertions))]"]
            .into_iter()
            .find(|attribute| source[index..].starts_with(attribute))
        {
            let end = attributed_item_end(source, index, attribute.len());
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if source[index..].starts_with("//") {
            let end = source[index..]
                .find('\n')
                .map_or(bytes.len(), |offset| index + offset);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if source[index..].starts_with("/*") {
            let end = source[index + 2..]
                .find("*/")
                .map_or(bytes.len(), |offset| index + 2 + offset + 2);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if bytes[index] == b'"' {
            let end = skip_quoted(bytes, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if bytes[index] == b'\'' {
            let end = skip_char(bytes, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        if bytes[index] == b'r' && is_raw_string_start(bytes, index) {
            let end = skip_raw_string(bytes, index);
            blank_into(&mut out, bytes, index, end);
            index = end;
            continue;
        }
        let character = source[index..].chars().next().expect("char boundary");
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// Blank `bytes[start..end]`, keeping newlines so line numbers survive.
fn blank_into(out: &mut String, bytes: &[u8], start: usize, end: usize) {
    for byte in &bytes[start..end] {
        out.push(if *byte == b'\n' { '\n' } else { ' ' });
    }
}

/// The byte just past the test-only attributed item starting at `start`.
fn attributed_item_end(source: &str, start: usize, attribute_len: usize) -> usize {
    let bytes = source.as_bytes();
    let mut cursor = start + attribute_len;
    while cursor < bytes.len() && bytes[cursor] != b'{' && bytes[cursor] != b';' {
        cursor += 1;
    }
    match bytes.get(cursor) {
        Some(b'{') => match_brace(bytes, cursor),
        Some(b';') => cursor + 1,
        _ => bytes.len(),
    }
}

/// The byte just past the `}` matching the `{` at `open`.
fn match_brace(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    let mut index = open;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => {
                depth += 1;
                index += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                index += 1;
                if depth == 0 {
                    return index;
                }
            }
            b'"' => index = skip_quoted(bytes, index),
            b'\'' => index = skip_char(bytes, index),
            b'r' if is_raw_string_start(bytes, index) => index = skip_raw_string(bytes, index),
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/')
                {
                    index += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            _ => index += 1,
        }
    }
    bytes.len()
}

fn skip_quoted(bytes: &[u8], open: usize) -> usize {
    let mut index = open + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The byte after a char literal at `index`, or `index + 1` for a lifetime.
fn skip_char(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index + 1;
    if bytes.get(cursor) == Some(&b'\\') {
        cursor += 2;
        return if bytes.get(cursor) == Some(&b'\'') {
            cursor + 1
        } else {
            index + 1
        };
    }
    while cursor < bytes.len() && !bytes[cursor].is_ascii() {
        cursor += 1;
    }
    cursor += 1;
    if bytes.get(cursor) == Some(&b'\'') {
        cursor + 1
    } else {
        index + 1
    }
}

fn is_raw_string_start(bytes: &[u8], index: usize) -> bool {
    if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_') {
        return false;
    }
    let mut cursor = index + 1;
    while bytes.get(cursor) == Some(&b'#') {
        cursor += 1;
    }
    bytes.get(cursor) == Some(&b'"')
}

fn skip_raw_string(bytes: &[u8], index: usize) -> usize {
    let mut cursor = index + 1;
    let mut hashes = 0usize;
    while bytes.get(cursor) == Some(&b'#') {
        hashes += 1;
        cursor += 1;
    }
    cursor += 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"' {
            let mut closing = 0usize;
            while closing < hashes && bytes.get(cursor + 1 + closing) == Some(&b'#') {
                closing += 1;
            }
            if closing == hashes {
                return cursor + 1 + hashes;
            }
        }
        cursor += 1;
    }
    bytes.len()
}

/// Whether `haystack` contains `token` bounded by non-identifier characters, so
/// `PackageIndex::scan_from` is not a `PackageIndex::scan` and a type named
/// `fs::` cannot be spelled by an identifier ending in `fs`.
fn contains_token(haystack: &str, token: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(token) {
        let at = from + offset;
        let starts_a_word = haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|previous| !is_identifier_char(previous));
        let ends_a_word = haystack[at + token.len()..]
            .chars()
            .next()
            .is_none_or(|next| !is_identifier_char(next));
        if starts_a_word && ends_a_word {
            return true;
        }
        from = at + token.len();
    }
    false
}

fn is_identifier_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}
