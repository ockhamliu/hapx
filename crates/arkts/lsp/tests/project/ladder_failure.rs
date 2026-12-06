//! `R1-EXPLICIT-EXTENSION-LADDER-FAILURE`: a candidate base that is an existing
//! **file** is not a load failure.
//!
//! The relative ladder probes `<target>`, `<target>.ets`, ..., then
//! `<target>/index.ets`. When `<target>` is an existing *file* — the normal
//! shape of `import './x.ets'`, and of any relative import of a non-source file
//! — the index candidates live under a path that cannot be a directory. The
//! provider answers "not a directory", which is exactly the knowledge
//! [`DirAnswer::Missing`] documents as publishable **absence** ("the path does
//! not exist, or a file is in the way"). Classifying it as
//! [`DirAnswer::Unavailable`] instead puts the file in the memo's
//! `unlistable_dirs`, and [`LoadReport::failures`] then carries an entry for a
//! perfectly healthy project — which moves `input_completeness` to incomplete
//! **permanently**, so every project-wide answer that must prove completeness
//! (rename/references over a closed importer) fails closed forever.
//!
//! The pins come in pairs, in both directions, and **both directions are
//! enforced by named pins below** — the negative one is not prose:
//!
//! * **absence must not broaden** — a path the provider could not answer for
//!   still answers [`DirAnswer::Unavailable`] and still lands in
//!   [`LoadReport::failures`] with its `Unreadable` kind, and a budget stop
//!   still reports `truncated` instead of a silently empty "complete" project:
//!   `the_memory_provider_keeps_an_injected_failure_unreadable`,
//!   `an_unreadable_directory_is_still_a_failure_and_keeps_the_table_incomplete`
//!   (view, memo and loader layers, exact counts),
//!   `an_injected_file_failure_is_a_failure_and_a_missing_import_is_a_removal`,
//!   `a_budget_truncated_load_is_still_incomplete`,
//!   `a_directory_budget_stop_is_still_a_truncation`; the production half of
//!   the same boundary is
//!   `a_real_unlistable_directory_still_fails_the_load` (skipped with a notice
//!   when the process is privileged enough to list a mode-000 directory);
//! * the fix must hold for the **production provider** (`FsLoaderIo` over a
//!   real tempdir) and for the hermetic `MemLoaderIo`, so the two providers
//!   agree about the input model rather than one hiding the other's defect:
//!   `both_providers_answer_a_file_as_not_a_directory`.
//!
//! The distinction the negative pins exist for is one path answering two ways:
//! `read_dir(<file>)` is `NotFound` when the store holds a healthy file and
//! `Unreadable` when the store was told that reading it fails, so "not a
//! directory" is a statement about what the provider *knows*, not a blanket
//! "files are absent".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::{LoadBudget, LoadReport};
use arkts_lsp::analysis::snapshot::InputCompleteness;
use arkts_lsp::analysis::workspace_index::{PathStatus, SkipReason, SkippedFile};
use arkts_lsp::base_db::{
    DEFAULT_DIR_ENTRY_LIMIT, DirAnswer, FsLoaderIo, InputError, InputView, LoaderIo, MemLoaderIo,
    SeamView,
};
use arkts_lsp::features::rename::rename;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

// ------------------------------------------------------- real fs fixture

/// A minimal discoverable project written to a real directory.
struct RealProject {
    temp: tempfile::TempDir,
    /// `<root>/entry/src/main/ets`
    ets: PathBuf,
    page: PathBuf,
    shared: PathBuf,
}

const PAGE_TEXT: &str = "import { helper } from './shared.ets';\nexport const page = helper;\n";
const SHARED_TEXT: &str = "export const helper = 1;\n";

impl RealProject {
    fn new(page_text: &str, extra: &[(&str, &str)]) -> RealProject {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let ets = root.join("entry/src/main/ets");
        std::fs::create_dir_all(&ets).expect("source root");
        std::fs::write(
            root.join("build-profile.json5"),
            "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
        )
        .expect("build profile");
        std::fs::write(
            root.join("entry/src/main/module.json5"),
            "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/page.ets\"\n}\n",
        )
        .expect("module manifest");
        let page = ets.join("page.ets");
        let shared = ets.join("shared.ets");
        std::fs::write(&page, page_text).expect("page");
        std::fs::write(&shared, SHARED_TEXT).expect("shared");
        for (name, text) in extra {
            let path = ets.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("extra parent");
            }
            std::fs::write(&path, text).expect("extra file");
        }
        // An SDK root that declares nothing: the model is unavailable but the
        // project table is unaffected.
        std::fs::create_dir_all(root.join("sdk/openharmony/ets/api")).expect("sdk api");
        RealProject {
            temp,
            ets,
            page,
            shared,
        }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn host(&self) -> AnalysisHost {
        let project = Arc::new(
            ProjectModel::discover_with_error(self.root()).expect("the project discovers"),
        );
        let sdk = Arc::new(SdkModel::new(self.root().join("sdk")));
        AnalysisHost::new(project, sdk)
    }
}

fn render_failures(report: &LoadReport) -> Vec<String> {
    report
        .failures
        .iter()
        .map(|(path, error)| format!("{}: {error}", path.display()))
        .collect()
}

fn describe(completeness: InputCompleteness) -> String {
    format!(
        "targets={} loaded={} truncated={} failures={}",
        completeness.targets, completeness.loaded, completeness.truncated, completeness.failures
    )
}

// divergence: the signature differs from arkts_lsp_test_support::coords::position_of (arity or return type).
fn position_of(text: &str, needle: &str) -> lsp_types::Position {
    let offset = text.find(needle).expect("needle");
    let prefix = &text[..offset];
    let line = prefix.matches('\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|index| index + 1).unwrap_or(0);
    lsp_types::Position {
        line,
        character: (offset - line_start) as u32,
    }
}

// ------------------------------------------------------------- real fs pins

/// The production provider over a real tempdir: `import './shared.ets'` names
/// an existing file, so the ladder's `<file>/index.ets` probes must resolve to
/// "absent", never to a load failure.
#[test]
fn a_real_project_with_an_explicit_extension_import_loads_without_failures() {
    let project = RealProject::new(PAGE_TEXT, &[]);
    let mut host = project.host();
    let load = host.preload_project();
    println!(
        "REAL explicit-extension report failures={:?} truncated={}",
        render_failures(&load.report),
        load.report.truncated
    );
    assert!(
        load.report.failures.is_empty(),
        "a file probed as a directory is absent, not a failure: {:?}",
        render_failures(&load.report)
    );
    let completeness = host.input_completeness();
    println!("REAL completeness {completeness:?}");
    assert!(
        completeness.is_complete(),
        "a healthy project is complete: {}",
        describe(completeness)
    );
    assert!(host.project_inputs_complete());
    // The removed paths are the module's `oh-package.json5`, which the load
    // probes after the walk to name the workspace's packages, and
    // the module's own `build-profile.json5`, probed for the same reason since
    // the project name model was wired. This project publishes
    // neither, so the probes are the published absences — never a
    // failure, and never a target the walk needed.
    assert_eq!(
        load.report.removed,
        vec![
            project.root().join("oh-package.json5"),
            project.root().join("AppScope/app.json5"),
            project.root().join("hvigor/hvigor-config.json5"),
            project.root().join("code-linter.json5"),
            project.root().join("entry/build-profile.json5"),
            project.root().join("entry/oh-package.json5"),
            project.root().join("entry/src/main/config.json"),
            project.root().join("entry/oh_modules/.ohpm/lock.json5"),
        ],
        "the missing root/module manifests and the module lock (-B, ) are the only absences"
    );
    assert!(
        load.targets.contains(&project.page),
        "the page is still a check target: {:?}",
        load.targets
    );

    // The ladder's *outcome* is unchanged: the explicit-extension candidate
    // still binds, and to the file the specifier named.
    let index = host.workspace_index();
    assert_eq!(index.status_of(&project.page), PathStatus::Indexed);
    let edges = index.imports_of(&project.page);
    assert_eq!(edges.len(), 1, "one import edge: {edges:?}");
    assert_eq!(edges[0].target, project.shared);
}

/// The hermetic provider must classify the same shape the same way: a
/// registered file read as a directory is not a directory, so it is absent.
#[test]
fn the_memory_provider_classifies_a_file_read_as_a_directory_as_absent() {
    let io = MemLoaderIo::new();
    io.add_file("/p/src/shared.ets", SHARED_TEXT)
        .add_dir("/p/src/nested");
    let answer = io
        .read_dir(Path::new("/p/src/shared.ets"), DEFAULT_DIR_ENTRY_LIMIT)
        .expect_err("a file is not a directory");
    println!("MEM read_dir(<file>) = {answer:?}");
    assert!(
        answer.is_not_found(),
        "a file read as a directory is NotFound, not Unreadable: {answer:?}"
    );
    assert_eq!(answer, InputError::not_found("/p/src/shared.ets"));
    // A real directory and a genuinely missing path keep their answers.
    assert!(
        io.read_dir(Path::new("/p/src/nested"), DEFAULT_DIR_ENTRY_LIMIT)
            .is_ok()
    );
    assert!(
        io.read_dir(Path::new("/p/src/nope"), DEFAULT_DIR_ENTRY_LIMIT)
            .expect_err("missing")
            .is_not_found()
    );
}

/// The fix's **negative direction, at the provider**: the classification is a
/// statement about what the store *knows*, not a blanket "files and failures
/// are absent". The same path answers two ways, and a path the store was told
/// it cannot read is never reported as `NotFound`.
///
/// This is the control mutation **M13** ("over-broaden absence: let an injected
/// failure answer `NotFound`") reddens at the lowest layer: if either failing
/// arm below returns `NotFound`, a provider can buy "no spurious ladder
/// failures" by calling every unanswerable path absent, and the loader stops
/// being able to tell a healthy project from one it could not read.
#[test]
fn the_memory_provider_keeps_an_injected_failure_unreadable() {
    let ok = "/p/src/ok.ets";
    let bad = "/p/src/bad.ets";
    let bad_dir = "/p/src/bad_dir";
    let missing = "/p/src/gone.ets";
    let io = MemLoaderIo::new();
    io.add_file(ok, "export const ok = 1;\n")
        .add_file(bad, SHARED_TEXT)
        .add_dir(bad_dir)
        .fail(bad, "injected read failure")
        .fail(bad_dir, "injected listing failure");

    // A healthy file: text reads, and it is not a directory (the fixed
    // direction, same path as `bad` below).
    assert_eq!(
        io.read_text(Path::new(ok)).expect("healthy file").as_ref(),
        "export const ok = 1;\n"
    );
    let healthy_as_dir = io
        .read_dir(Path::new(ok), DEFAULT_DIR_ENTRY_LIMIT)
        .expect_err("a file");
    assert_eq!(healthy_as_dir, InputError::not_found(ok));

    // The same file, with reads injected to fail: `Unreadable`, never
    // `NotFound`.
    let failed_file = io.read_text(Path::new(bad)).expect_err("injected");
    println!("MEM injected file read = {failed_file:?}");
    assert_eq!(failed_file.path(), Path::new(bad));
    assert!(
        !failed_file.is_not_found(),
        "an injected read failure is not an absence: {failed_file:?}"
    );
    assert!(
        matches!(failed_file, InputError::Unreadable { .. }),
        "and it keeps the unreadable kind: {failed_file:?}"
    );

    // An injected listing failure on a *directory*: same answer.
    let failed_dir = io
        .read_dir(Path::new(bad_dir), DEFAULT_DIR_ENTRY_LIMIT)
        .expect_err("injected");
    println!("MEM injected dir listing = {failed_dir:?}");
    assert!(
        matches!(failed_dir, InputError::Unreadable { .. }),
        "an injected listing failure keeps the unreadable kind: {failed_dir:?}"
    );

    // The contrast that makes the two kinds distinguishable at all: a path the
    // store simply does not hold is `NotFound`.
    let gone = io.read_text(Path::new(missing)).expect_err("missing");
    assert!(gone.is_not_found());
    assert!(
        io.read_dir(Path::new(missing), DEFAULT_DIR_ENTRY_LIMIT)
            .expect_err("missing")
            .is_not_found()
    );

    // The *view* must not launder a failure into an absence either: asked
    // through the memo, the unanswerable directory is `Unavailable` and lands
    // in `unlistable_dirs`, the unreadable file is not recorded absent, and
    // only the genuinely missing path is.
    let view = SeamView::new(&io);
    assert!(view.text(Path::new(bad)).is_none());
    assert!(view.text(Path::new(missing)).is_none());
    assert!(
        matches!(
            view.answer_dir(Path::new(bad_dir)),
            DirAnswer::Unavailable(_)
        ),
        "a directory the provider could not list is not an absent one"
    );
    assert_eq!(
        view.memo()
            .unlistable_dirs()
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>(),
        vec![PathBuf::from(bad_dir)],
        "the unanswerable directory is recorded unlistable"
    );
    assert_eq!(
        view.memo().absent_files(),
        vec![PathBuf::from(missing)],
        "the failed file is not published as an absence"
    );
    assert!(
        view.memo().absent_dirs().is_empty(),
        "and neither is the unlistable directory"
    );
}

/// The same project shape through the hermetic provider: no failure, complete
/// table, and a project-wide rename that needs the complete table answers.
#[test]
fn an_explicit_extension_import_leaves_the_memory_loaded_table_complete() {
    let io = MemLoaderIo::new();
    io.add_file("/m/proj/entry/src/main/ets/page.ets", PAGE_TEXT)
        .add_file("/m/proj/entry/src/main/ets/shared.ets", SHARED_TEXT);
    let project = Arc::new(memory_project("/m/proj"));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), Arc::new(io));
    let load = host.preload_project();
    println!(
        "MEM explicit-extension report failures={:?}",
        render_failures(&load.report)
    );
    assert!(
        load.report.failures.is_empty(),
        "a file probed as a directory is absent, not a failure: {:?}",
        render_failures(&load.report)
    );
    let completeness = host.input_completeness();
    println!("MEM completeness {completeness:?}");
    assert!(
        completeness.is_complete(),
        "a healthy project is complete: {}",
        describe(completeness)
    );

    let page = "/m/proj/entry/src/main/ets/page.ets";
    host.open(Document::from_path(
        path_to_uri(Path::new(page)),
        Path::new(page),
        1,
        PAGE_TEXT,
    ));
    let snapshot = host.snapshot();
    let outcome = rename(
        &snapshot,
        &path_to_uri(Path::new(page)),
        position_of(PAGE_TEXT, "helper"),
        "renamed",
    );
    println!("MEM rename = {outcome:?}");
    assert!(
        matches!(outcome, Ok(Some(_))),
        "the complete table allows the project-wide rename: {outcome:?}"
    );
}

/// The two providers must agree on the one answer the input model keys on:
/// `answer_dir(<existing file>) == Missing` ("not a directory ⇒ absent"), on
/// the real filesystem and in the hermetic store alike. `Unavailable` here is
/// what turns a healthy project's ladder probe into a recorded failure.
#[test]
fn both_providers_answer_a_file_as_not_a_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file = temp.path().join("shared.ets");
    std::fs::write(&file, SHARED_TEXT).expect("file");
    let nested = file.join("index.ets");

    let fs = FsLoaderIo;
    let fs_view = SeamView::new(&fs);
    let fs_answer = fs_view.answer_dir(&file);
    let fs_nested = fs_view.answer_dir(&nested);
    println!("PROVIDER fs answer_dir(<file>) = {fs_answer:?} nested = {fs_nested:?}");
    assert_eq!(fs_answer, DirAnswer::Missing);
    assert_eq!(fs_nested, DirAnswer::Missing);

    let mem = MemLoaderIo::new();
    mem.add_file(&file, SHARED_TEXT);
    let mem_view = SeamView::new(&mem);
    let mem_answer = mem_view.answer_dir(&file);
    let mem_nested = mem_view.answer_dir(&nested);
    println!("PROVIDER mem answer_dir(<file>) = {mem_answer:?} nested = {mem_nested:?}");
    assert_eq!(
        mem_answer, fs_answer,
        "the hermetic provider answers the production provider's question the same way"
    );
    assert_eq!(mem_nested, fs_nested);

    // A path the provider cannot answer for stays "cannot tell" in both.
    let blocked = temp.path().join("blocked");
    mem.add_dir(&blocked).fail(&blocked, "permission denied");
    let fs_blocked = temp.path().join("blocked-fs");
    std::fs::create_dir_all(&fs_blocked).expect("dir");
    assert!(matches!(
        mem_view.answer_dir(&blocked),
        DirAnswer::Unavailable(_)
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fs_blocked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod");
        // A privileged process (for example the CI job container, which runs as
        // root) bypasses the permission bits and lists the directory anyway: it
        // cannot build the shape, so say so instead of asserting a vacuous pass.
        // The hermetic provider above already pins the `Unavailable`
        // classification; `a_real_unlistable_directory_still_fails_the_load`
        // guards its `chmod` fixture the same way.
        let unlistable = std::fs::read_dir(&fs_blocked).is_err();
        let fs_blocked_answer = fs_view.answer_dir(&fs_blocked);
        std::fs::set_permissions(&fs_blocked, std::fs::Permissions::from_mode(0o755))
            .expect("chmod back");
        println!(
            "PROVIDER fs answer_dir(<unreadable dir>) = {fs_blocked_answer:?} unlistable={unlistable}"
        );
        if !unlistable {
            println!("PROVIDER fs unreadable-dir SKIPPED: this process lists a mode-000 directory");
        } else {
            assert!(
                matches!(fs_blocked_answer, DirAnswer::Unavailable(_)),
                "an unlistable directory is not an absent one: {fs_blocked_answer:?}"
            );
        }
    }
}

/// A relative import of a **non-source** file takes the same ladder shape, and
/// must not fail the load either. The file still reaches the table and is still
/// ledgered as skipped — the two holes in the coverage ledger are independent,
/// and the fix closes only the load's own.
#[test]
fn a_real_project_importing_a_non_source_file_loads_without_failures() {
    let page_text = "import data from './data.json5';\nexport const page = data;\n";
    let project = RealProject::new(page_text, &[("data.json5", "{ value: 1 }\n")]);
    let data = project.ets.join("data.json5");
    let mut host = project.host();
    let load = host.preload_project();
    println!(
        "REAL non-source report failures={:?} truncated={}",
        render_failures(&load.report),
        load.report.truncated
    );
    assert!(
        load.report.failures.is_empty(),
        "a file probed as a directory is absent, not a failure: {:?}",
        render_failures(&load.report)
    );
    let completeness = host.input_completeness();
    assert!(
        completeness.is_complete(),
        "a healthy project is complete: {}",
        describe(completeness)
    );
    assert!(
        load.targets.contains(&project.page),
        "the page is still a check target: {:?}",
        load.targets
    );

    // The ledger's *other* hole is untouched: the non-source file the closure
    // pulled in is still skipped, honestly, and still fails the fail-closed
    // verdict for its own reason.
    let index = host.workspace_index();
    let coverage = index.coverage();
    // The closure pulled the non-source target into the table; the two
    // dependency manifests are in it too (`build-profile.json5` and
    // `module.json5`, published by the post-walk manifest probe of ), and
    // they are skipped for the same honest reason.
    let skipped: Vec<SkippedFile> = coverage
        .skipped
        .iter()
        .map(|file| SkippedFile {
            path: file.path.clone(),
            reason: file.reason,
        })
        .collect();
    let expected_skipped: Vec<SkippedFile> = vec![
        SkippedFile {
            path: project.temp.path().join("build-profile.json5"),
            reason: SkipReason::NoParserInputs,
        },
        SkippedFile {
            path: data.clone(),
            reason: SkipReason::NoParserInputs,
        },
        SkippedFile {
            path: project.temp.path().join("entry/src/main/module.json5"),
            reason: SkipReason::NoParserInputs,
        },
    ];
    let mut expected_skipped = expected_skipped;
    expected_skipped.sort_by(|left, right| left.path.cmp(&right.path));
    assert_eq!(
        skipped, expected_skipped,
        "the closure pulled the non-source target into the table"
    );
    assert!(coverage.input_completeness.is_complete());
    assert!(coverage.input_completeness.failures == 0);
    assert!(
        !coverage.complete,
        "a skipped table file still fails the verdict closed, on its own evidence"
    );
}

// ------------------------------------------------------- the other direction

/// An unreadable **directory** is not an absent one: the walk cannot connect
/// anything below it, so the load still records the failure and the table stays
/// incomplete.
#[test]
fn an_unreadable_directory_is_still_a_failure_and_keeps_the_table_incomplete() {
    let ets = "/m/proj/entry/src/main/ets";
    let page = format!("{ets}/page.ets");
    let shared = format!("{ets}/shared.ets");
    let broken = format!("{ets}/broken");
    let io = MemLoaderIo::new();
    io.add_file(&page, PAGE_TEXT)
        .add_file(&shared, SHARED_TEXT)
        .add_dir(&broken)
        .fail(&broken, "injected listing failure");
    let project = Arc::new(memory_project("/m/proj"));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), Arc::new(io));
    let load = host.preload_project();
    println!(
        "MEM unreadable-dir failures={:?} truncated={}",
        render_failures(&load.report),
        load.report.truncated
    );

    // The view layer: `Unavailable`, and recorded as unlistable rather than
    // absent.
    {
        let io = MemLoaderIo::new();
        io.add_dir(&broken)
            .fail(&broken, "injected listing failure");
        let view = SeamView::new(&io);
        assert!(
            matches!(
                view.answer_dir(Path::new(&broken)),
                DirAnswer::Unavailable(_)
            ),
            "a directory the provider could not list is not an absent one"
        );
        assert_eq!(view.dir(Path::new(&broken)), None);
        assert!(view.memo().absent_dirs().is_empty());
    }

    // The loader layer: exactly one failure, the directory, with its
    // `Unreadable` kind — and a failure is not a truncation.
    assert_eq!(
        load.report.failures.len(),
        1,
        "exactly one failure: {:?}",
        render_failures(&load.report)
    );
    assert_eq!(load.report.failures[0].0, PathBuf::from(&broken));
    assert!(
        matches!(load.report.failures[0].1, InputError::Unreadable { .. }),
        "the failure keeps its unreadable kind: {:?}",
        render_failures(&load.report)
    );
    assert!(
        !load.report.truncated,
        "an unanswerable directory is a failure, not a budget stop"
    );
    assert_eq!(
        load.report.removed,
        vec![
            PathBuf::from("/m/proj/build-profile.json5"),
            PathBuf::from("/m/proj/oh-package.json5"),
            PathBuf::from("/m/proj/AppScope/app.json5"),
            PathBuf::from("/m/proj/hvigor/hvigor-config.json5"),
            PathBuf::from("/m/proj/code-linter.json5"),
            PathBuf::from("/m/proj/entry/build-profile.json5"),
            PathBuf::from("/m/proj/entry/oh-package.json5"),
            PathBuf::from("/m/proj/entry/src/main/module.json5"),
            PathBuf::from("/m/proj/entry/src/main/config.json"),
            PathBuf::from("/m/proj/entry/oh_modules/.ohpm/lock.json5"),
        ],
        "the only absences are the dependency manifests the post-walk probe names \
         (, each module's own build profile for , and the \
         project-root declarations for )"
    );

    // And the completeness claim fails closed on it.
    let completeness = host.input_completeness();
    assert_eq!(completeness.targets, 2, "the walk enumerated what it could");
    assert_eq!(completeness.failures, 1);
    assert!(
        !completeness.is_complete(),
        "an unlistable directory leaves the table incomplete: {}",
        describe(completeness)
    );
    assert!(!host.project_inputs_complete());
}

/// The production provider, same boundary: a source directory the process may
/// not list is a recorded failure and an incomplete table — never an absence.
///
/// `chmod 000` is how the shape is built; a privileged process (or a
/// filesystem that ignores the mode) cannot construct it, and the test says so
/// instead of asserting a vacuous pass.
#[cfg(unix)]
#[test]
fn a_real_unlistable_directory_still_fails_the_load() {
    use std::os::unix::fs::PermissionsExt;

    let project = RealProject::new(PAGE_TEXT, &[("broken/hidden.ets", SHARED_TEXT)]);
    let broken = project.ets.join("broken");
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    // A privileged process (or a filesystem that ignores the mode) cannot
    // build the shape; say so instead of asserting a vacuous pass.
    if std::fs::read_dir(&broken).is_ok() {
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755))
            .expect("chmod back");
        println!("REAL unlistable-dir SKIPPED: this process lists a mode-000 directory");
        return;
    }

    let mut host = project.host();
    let load = host.preload_project();

    // Restore before asserting so a failed assertion still leaves a removable
    // tempdir behind.
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).expect("chmod back");

    println!(
        "REAL unlistable-dir failures={:?} truncated={}",
        render_failures(&load.report),
        load.report.truncated
    );
    assert!(
        load.report
            .failures
            .iter()
            .any(|(path, error)| path == &broken && !error.is_not_found()),
        "an unlistable directory is a failure, not an absence: {:?}",
        render_failures(&load.report)
    );
    let completeness = host.input_completeness();
    assert!(
        !completeness.is_complete(),
        "an unlistable directory leaves the table incomplete: {}",
        describe(completeness)
    );
}

/// The file-read half of the same boundary, at the loader: an injected read
/// failure is a **failure** with its `Unreadable` kind and is *not* withdrawn,
/// while a specifier the provider answers `NotFound` for is a **removal** — the
/// two records the load keeps apart, on one fixture. The healthy control (the
/// same project without the injection) is complete, so the negative assertions
/// are not vacuous.
#[test]
fn an_injected_file_failure_is_a_failure_and_a_missing_import_is_a_removal() {
    let ets = "/m/proj/entry/src/main/ets";
    let page = format!("{ets}/page.ets");
    let broken = format!("{ets}/broken.ets");
    let missing = format!("{ets}/missing");
    let page_text = "import './missing';\nexport const p = 1;\n";

    let build = |inject: bool| {
        let io = MemLoaderIo::new();
        io.add_file(&page, page_text).add_file(&broken, SHARED_TEXT);
        if inject {
            io.fail(&broken, "injected read failure");
        }
        let project = Arc::new(memory_project("/m/proj"));
        let mut host =
            AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), Arc::new(io));
        let load = host.preload_project();
        (host, load)
    };

    // The control: nothing injected, so the table is complete and the load
    // records a single *removal* for the specifier nothing answers.
    let (control, control_load) = build(false);
    assert_eq!(
        control_load.report.removed,
        vec![
            PathBuf::from(&missing),
            PathBuf::from("/m/proj/build-profile.json5"),
            PathBuf::from("/m/proj/oh-package.json5"),
            PathBuf::from("/m/proj/AppScope/app.json5"),
            PathBuf::from("/m/proj/hvigor/hvigor-config.json5"),
            PathBuf::from("/m/proj/code-linter.json5"),
            PathBuf::from("/m/proj/entry/build-profile.json5"),
            PathBuf::from("/m/proj/entry/oh-package.json5"),
            PathBuf::from("/m/proj/entry/src/main/module.json5"),
            PathBuf::from("/m/proj/entry/src/main/config.json"),
            PathBuf::from("/m/proj/entry/oh_modules/.ohpm/lock.json5"),
        ],
        "the unresolved specifier is a removal, and so is each module-manifest \
         probe that follows the walk (, and each module's own build \
         profile since )"
    );
    assert!(
        control_load.report.failures.is_empty(),
        "and not a failure: {:?}",
        render_failures(&control_load.report)
    );
    assert!(control.input_completeness().is_complete());

    // The injected run: the same project, one file the provider cannot read.
    let (host, load) = build(true);
    println!(
        "MEM injected-file failures={:?} removed={:?} truncated={}",
        render_failures(&load.report),
        load.report.removed,
        load.report.truncated
    );
    assert_eq!(
        load.report.failures.len(),
        1,
        "exactly one failure: {:?}",
        render_failures(&load.report)
    );
    assert_eq!(load.report.failures[0].0, PathBuf::from(&broken));
    assert!(
        matches!(load.report.failures[0].1, InputError::Unreadable { .. }),
        "the injected read failure keeps its kind: {:?}",
        render_failures(&load.report)
    );
    assert_eq!(
        load.report.removed,
        vec![
            PathBuf::from(&missing),
            PathBuf::from("/m/proj/build-profile.json5"),
            PathBuf::from("/m/proj/oh-package.json5"),
            PathBuf::from("/m/proj/AppScope/app.json5"),
            PathBuf::from("/m/proj/hvigor/hvigor-config.json5"),
            PathBuf::from("/m/proj/code-linter.json5"),
            PathBuf::from("/m/proj/entry/build-profile.json5"),
            PathBuf::from("/m/proj/entry/oh-package.json5"),
            PathBuf::from("/m/proj/entry/src/main/module.json5"),
            PathBuf::from("/m/proj/entry/src/main/config.json"),
            PathBuf::from("/m/proj/entry/oh_modules/.ohpm/lock.json5"),
        ],
        "an unreadable file is never withdrawn as absent; the missing specifier \
         and the absent dependency-manifest probes are (, plus \
         each module's own build profile for )"
    );
    assert!(!load.report.truncated);

    let completeness = host.input_completeness();
    assert_eq!(completeness.failures, 1);
    assert_eq!(
        completeness.loaded, 1,
        "the unreadable file was not published"
    );
    assert_eq!(completeness.targets, 2);
    assert!(
        !completeness.is_complete(),
        "an unreadable file leaves the table incomplete: {}",
        describe(completeness)
    );
    assert!(!host.project_inputs_complete());
}

/// A file budget that cuts the closure is a truncation: `truncated` is set, the
/// table is incomplete — and it is **not** a failure, which is the distinction
/// a budget refusal must keep (the refusal answers `Unavailable` to the ladder
/// but is not evidence about any path).
#[test]
fn a_budget_truncated_load_is_still_incomplete() {
    let ets = "/m/proj/entry/src/main/ets";
    let build = |max_files: usize| {
        let io = MemLoaderIo::new();
        io.add_file(format!("{ets}/page.ets"), PAGE_TEXT)
            .add_file(format!("{ets}/shared.ets"), SHARED_TEXT);
        let project = Arc::new(memory_project("/m/proj"));
        let mut host =
            AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), Arc::new(io))
                .with_load_budget(LoadBudget {
                    max_files,
                    max_dirs: 1024,
                    max_rounds: 4,
                    ..LoadBudget::default()
                });
        let load = host.preload_project();
        (host, load)
    };

    // The control: the same fixture with room for its closure is complete.
    let (control, control_load) = build(4096);
    assert!(!control_load.report.truncated);
    assert!(control.input_completeness().is_complete());

    // The budget cut: truncated, incomplete, and no path blamed for it.
    let (host, load) = build(1);
    println!(
        "MEM truncated report failures={:?} truncated={}",
        render_failures(&load.report),
        load.report.truncated
    );
    assert!(load.report.truncated, "the file budget cut the closure");
    assert!(
        load.report.failures.is_empty(),
        "a budget stop is a truncation, not a failure: {:?}",
        render_failures(&load.report)
    );
    let completeness = host.input_completeness();
    assert!(
        !completeness.is_complete(),
        "a truncated load is incomplete: {}",
        describe(completeness)
    );
    assert!(completeness.truncated);
    assert!(completeness.loaded < completeness.targets);
    assert!(!host.project_inputs_complete());
}

/// A directory budget that cuts the enumeration is a truncation too: the walk
/// stops, `truncated` says so, and the result is **never** a silently empty
/// project that claims completeness over an empty target set.
#[test]
fn a_directory_budget_stop_is_still_a_truncation() {
    let ets = "/m/proj/entry/src/main/ets";
    let io = MemLoaderIo::new();
    io.add_file(format!("{ets}/page.ets"), PAGE_TEXT)
        .add_file(format!("{ets}/shared.ets"), SHARED_TEXT);
    let project = Arc::new(memory_project("/m/proj"));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), Arc::new(io))
        .with_load_budget(LoadBudget {
            max_files: 4096,
            max_dirs: 0,
            max_rounds: 4,
            ..LoadBudget::default()
        });
    let load = host.preload_project();
    println!(
        "MEM dir-budget report failures={:?} truncated={} targets={}",
        render_failures(&load.report),
        load.report.truncated,
        load.targets.len()
    );
    assert!(
        load.report.truncated,
        "the directory budget cut the walk: {load:?}"
    );
    assert!(
        load.targets.is_empty(),
        "the stop happens before the first listing: {:?}",
        load.targets
    );
    assert!(
        load.report.failures.is_empty(),
        "a budget stop blames no path: {:?}",
        render_failures(&load.report)
    );
    let completeness = host.input_completeness();
    assert!(completeness.truncated, "the claim carries the truncation");
    assert_eq!(completeness.targets, 0);
    assert!(
        !completeness.is_complete(),
        "an empty target set is not a complete project: {}",
        describe(completeness)
    );
    assert!(!host.project_inputs_complete());
}

/// The host shape the hermetic pins load: one module whose source root is
/// `<root>/entry/src/main/ets`, mirroring what discovery produces for the real
/// fixture.
fn memory_project(root: &str) -> ProjectModel {
    let root = PathBuf::from(root);
    ProjectModel {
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
        config_digest: String::new(),
    }
}
