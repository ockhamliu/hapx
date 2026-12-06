//! Fixture construction: project skeletons, documents and analysis snapshots.
//!
//! # The fixture environment
//!
//! A file-backed test uses a workspace whose root is fixed at
//! [`WORKSPACE_ROOT`] (`/workspace/project`), with an entry document at
//! [`DEFAULT_URI`]. The directory is never read: [`empty_project`] builds a
//! `ProjectModel` with the root recorded, no modules and no products, and
//! [`snapshot_for`] runs the analysis over exactly the text the test hands in.
//! A test that needs modules, an SDK or a loader picks the fuller constructors
//! ([`host_with`], [`preloaded_host`]) and passes its own `ProjectModel`.
//!
//! # Why the parameters are explicit
//!
//! A `snapshot_for` that silently used *its own* URI would change meaning when
//! a test reuses the name for a document at another path. Every constructor
//! here therefore takes the uri (and the project, where it matters) as an
//! argument, so a rewritten call site states which document it means.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::Diagnostic;
use arkts_lsp::analysis::bind_parsed;
use arkts_lsp::analysis::diagnostics::finalize;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::diagnostics::stages;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::project::{ModuleModel, SdkVersions};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::LanguageMode;
use arkts_lsp::syntax::{SyntaxFeature, parse_with_config};
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};

use crate::protocol::path_uri as uri;

/// Root of the canonical in-memory workspace.
pub const WORKSPACE_ROOT: &str = "/workspace/project";
/// `file://` URI of [`WORKSPACE_ROOT`].
pub const WORKSPACE_URI: &str = "file:///workspace/project";
/// The canonical entry document of an in-memory workspace.
pub const DEFAULT_URI: &str = "file:///workspace/project/entry/src/main/ets/pages/Index.ets";
/// Default `config_digest` for a test project; tests that assert on the digest
/// pass their own to [`empty_project`].
pub const DEFAULT_DIGEST: &str = "test-support";

/// A project rooted at [`WORKSPACE_ROOT`] with no modules, no products and an
/// empty SDK version set. `digest` is the caller's identity string: it is the
/// one field tests assert on, so it stays a parameter.
pub fn empty_project(digest: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(WORKSPACE_ROOT),
        workspace_uri: WORKSPACE_URI.to_string(),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: digest.to_string(),
    })
}

/// A project with one ArkTS module rooted at `root`, whose sources live under
/// `source_root`.
pub fn single_module_project(
    root: &Path,
    source_root: &Path,
    oh_modules: &[&Path],
    sdk: SdkVersions,
    digest: &str,
) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: source_root.to_path_buf(),
            language: LanguageKind::ArkTs,
            dependencies: std::collections::BTreeMap::new(),
            oh_modules_roots: oh_modules.iter().map(|path| path.to_path_buf()).collect(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk,
        issues: Vec::new(),
        config_digest: digest.to_string(),
    })
}

/// A document at `path` holding `text`, version 1.
pub fn document_for(path: &str, text: &str) -> Document {
    Document::from_path(uri(path), Path::new(path), 1, text)
}

/// A host over `project` with an explicit memory loader.
pub fn host_with(project: Arc<ProjectModel>, io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io)
}

/// A host over `project` that has run `preload_project`, with `io` attached.
pub fn preloaded_host(project: Arc<ProjectModel>, io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = host_with(project, io);
    host.preload_project();
    host
}

/// A snapshot of an in-memory workspace whose only document is `source` at
/// `uri`, over `project`.
///
/// The project is a parameter rather than a hidden [`empty_project`] default
/// because it carries the test's `config_digest`, and a caller that asserts on
/// that digest must get the one its own fixture chose.
pub fn snapshot_for(project: Arc<ProjectModel>, uri: &str, source: &str) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    host.open(Document::new(uri, 1, source));
    host.snapshot()
}

/// A snapshot over several in-memory documents, the first one opened last so
/// it is the active document.
pub fn snapshot_with(documents: &[(&str, &str)]) -> AnalysisSnapshot {
    let mut host = AnalysisHost::new(empty_project(DEFAULT_DIGEST), Arc::new(SdkModel::empty()));
    for (uri, text) in documents {
        host.open(Document::new(*uri, 1, *text));
    }
    host.snapshot()
}

/// Run the standard diagnostic stages for one file of a snapshot.
///
/// This mirrors what `internal_diagnostics` runs, but takes a *path* instead
/// of a uri and never interns a file, so it works for inputs the snapshot only
/// knows textually. The unresolved identifier report (TS 2304, issues
/// /) is part of the shared pipeline's `Full` profile, and this mirror
/// includes it for a projectable, non-SDK-owned path — the same gates
/// `internal_diagnostics_at` applies — so a caller comparing the helper with
/// `analysis::check::diagnostics(Full)` sees the same report. `semantic`/
/// `syntax` profiles do not carry it.
pub fn diagnostics_for_path(snapshot: &AnalysisSnapshot, path: &Path) -> Vec<Diagnostic> {
    let config = snapshot.parse_config_for_path(path).expect("parse config");
    let text = snapshot.text_for_path(path).expect("input text");
    let parsed = parse_with_config(&text, config);
    let mut diagnostics = stages::syntax_diagnostics(&parsed.errors);
    let bound = bind_parsed(&parsed);
    diagnostics.extend(bound.errors.clone());
    diagnostics.extend(stages::type_member_diagnostics(&text, &parsed.green));
    // The declaration stage's second declaration rule,
    // so this mirror stays a mirror: a helper that quietly skipped a stage the
    // pipeline runs would let a test pass on a file the editor warns about.
    diagnostics.extend(stages::unused_import_diagnostics(&parsed.green, &bound));
    diagnostics.extend(stages::resolution_diagnostics(
        snapshot,
        &path_to_uri(path),
        &parsed.module,
    ));
    if config.language_mode != LanguageMode::JavaScript {
        diagnostics.extend(arkts_lsp::analysis::ty::type_diagnostics(&parsed));
    }
    if config.language_mode == LanguageMode::ArkTs {
        diagnostics.extend(stages::restriction_diagnostics(&parsed.module, &text));
        // The same body map the pipeline's type stage lowered is not exposed
        // through this path helper, so the typed object-literal restriction
        // lowers it here. The helper is a mirror, not a second production
        // path; the product entry reads the snapshot's shared map.
        let body_map = arkts_lsp::analysis::body::BodyMap::lower(&parsed);
        diagnostics.extend(arkts_lsp::analysis::inferred_dynamic::diagnostics(
            &body_map,
        ));
        diagnostics.extend(arkts_lsp::analysis::untyped_object_literals::diagnostics(
            &body_map,
        ));
    }
    if config.language_mode == LanguageMode::ArkTs && config.supports(SyntaxFeature::ArkUiDsl) {
        diagnostics.extend(stages::arkui_diagnostics(
            &parsed.module,
            &text,
            snapshot.sdk.compile_sdk_level(),
        ));
    }
    // The shared pipeline's `Full` profile also runs the unresolved identifier
    // report (TS 2304, ); this path mirror keeps that stage so
    // it agrees with `analysis::check::diagnostics(Full)`. A path the snapshot
    // cannot project, or an SDK-owned declaration, stays silent — the same
    // gates `internal_diagnostics_at` applies. Narrower profiles never run it.
    if let Some(file_id) = snapshot.file_id_for_path(path) {
        let is_sdk_owned = snapshot.sdk.owns_declaration_file(path);
        if !is_sdk_owned {
            diagnostics.extend(arkts_lsp::analysis::unresolved_names::diagnostics(
                snapshot, file_id,
            ));
        }
    }
    finalize(diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
    use arkts_lsp::analysis::diagnostics::DiagnosticCode;
    use arkts_lsp::base_db::InputTransaction;

    /// The path mirror must answer exactly what the shared pipeline's `Full`
    /// profile answers, including the unresolved identifier report (TS 2304)
    /// that moved into the pipeline. An observed, complete ambient surface
    /// keeps the rule inside its envelope, so this is a live 2304 control, not
    /// a case where both sides are silent for lack of an SDK.
    #[test]
    fn diagnostics_for_path_mirrors_the_full_check_pipeline() {
        const SDK_ROOT: &str = "/mirror-sdk/sdk";
        const PROJECT: &str = "/mirror-project";
        const ETS: &str = "/mirror-project/entry/src/main/ets";
        const LIB: &str = "/mirror-project/entry/src/main/ets/lib.ets";
        const PAGE: &str = "/mirror-project/entry/src/main/ets/pages/Index.ets";

        let io = Arc::new(MemLoaderIo::new());
        io.add_file(
            format!("{SDK_ROOT}/openharmony/ets/global.d.ts"),
            "declare const console: Console;\ndeclare interface Console { log(message: string): void; }\n",
        )
        .add_file(
            format!("{SDK_ROOT}/openharmony/ets/component/text.d.ts"),
            "declare const Text: number;\n",
        )
        .add_file(
            format!("{SDK_ROOT}/openharmony/ets/api/global/resource.d.ts"),
            "declare const resource: number;\n",
        );
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        assert!(
            sdk.ambient_index().is_complete() && sdk.ambient_index().discovery().candidates > 0,
            "the fixture must observe a complete ambient surface: {:?}",
            sdk.ambient_index().discovery()
        );
        let project = single_module_project(
            Path::new(PROJECT),
            Path::new(ETS),
            &[],
            SdkVersions::default(),
            "mirror",
        );
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
        let mut transaction = InputTransaction::new();
        transaction.set_file(LIB, Arc::from("export const helper = 1;\n"), None, None);
        transaction.set_file(
            PAGE,
            Arc::from(
                "import { helper } from './lib';\nexport const total = helper + mirrorMissing;\n",
            ),
            None,
            None,
        );
        host.apply(transaction);
        let snapshot = host.snapshot();
        let path = Path::new(PAGE);
        let by_path = diagnostics_for_path(&snapshot, path);
        let file_id = snapshot
            .file_id_for_path(path)
            .expect("the published page has a file id");
        let by_pipeline = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
        assert_eq!(
            by_path, by_pipeline,
            "the path mirror and analysis::check::diagnostics(Full) must answer the same report"
        );
        assert_eq!(
            by_path
                .iter()
                .filter(|diagnostic| diagnostic.code == DiagnosticCode::CannotFindName)
                .count(),
            1,
            "the comparison is a live 2304 control: {by_path:?}"
        );
    }

    #[test]
    fn empty_project_records_the_canonical_root_and_the_caller_digest() {
        let project = empty_project("unit");
        assert_eq!(project.root, PathBuf::from(WORKSPACE_ROOT));
        assert_eq!(project.workspace_uri, WORKSPACE_URI);
        assert!(project.modules.is_empty());
        assert_eq!(project.config_digest, "unit");
    }

    #[test]
    fn snapshot_for_opens_exactly_one_document() {
        let snapshot = snapshot_for(empty_project("unit"), DEFAULT_URI, "const a = 1;\n");
        assert_eq!(snapshot.text_for_path(Path::new(WORKSPACE_ROOT)), None);
        assert!(snapshot.document(DEFAULT_URI).is_some());
        assert_eq!(snapshot.project.config_digest, "unit");
    }

    #[test]
    fn snapshot_with_opens_every_document() {
        let snapshot = snapshot_with(&[(DEFAULT_URI, "const a = 1;\n"), ("file:///other.ets", "")]);
        assert!(snapshot.document(DEFAULT_URI).is_some());
        assert!(snapshot.document("file:///other.ets").is_some());
    }
}
