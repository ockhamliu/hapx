//! The **opt-in** audit of the installed HarmonyOS SDK's ambient surface
//!
//! This is not part of the hermetic gate. `HAPX_DEVECO_ROOT` must name a
//! DevEco Studio **Contents** directory (the same contract `real_sdk_e2e.rs`
//! and `sdk_read_budget.rs` use); unset or empty skips with the greppable
//! line, and a set-but-invalid root fails. The SDK is read only.
//!
//! The audit answers three questions with facts rather than conventions:
//!
//! 1. **Surface** — how many ambient declaration files the installed SDK
//!    records, how many names its declaration-driven index observes, and
//!    whether every candidate was read. The counts are printed, and the
//!    completeness claim is asserted.
//! 2. **Business shape** — optionally, when `HAPX_SAMPLE_PROJECT_ROOT` names a
//!    sample-project checkout, load its multi-target project with
//!    the installed SDK and assert that no project file's plan is truncated.
//!    This is the measurement that exposed the 64-name / 32-file caps.
//! 3. **Built-in baseline** — the SDK's compiler package is the TypeScript
//!    version the pinned wrapper-member tables were measured against, and the
//!    ambient index resolves those wrapper members to the real `lib.es*.d.ts`
//!    files. An SDK whose compiler diverges fails this test instead of
//!    silently changing what "provably absent" means.
//!
//! The test never writes to the installation, never vendors an SDK file and
//! never guesses a default install.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::ambient::has_global_augmentation;
use arkts_lsp::resolution::bootstrap::{SdkBootstrapPlan, ambient_candidate_names};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ParseConfig;
use arkts_lsp_test_support::deveco::{self, DevEcoRoot};
use arkts_lsp_test_support::optin;
use sha2::{Digest, Sha256};

/// The variable that opts a project-shaped audit in. It is independent of
/// `HAPX_DEVECO_ROOT`: the SDK half runs against any installation, while the
/// project half needs a checkout.
const PROJECT_ENV_VAR: &str = "HAPX_SAMPLE_PROJECT_ROOT";

fn opt_in_root(context: &str) -> Option<DevEcoRoot> {
    deveco::opt_in_root_or_skip(context)
}

fn platform_dir(contents: &DevEcoRoot) -> PathBuf {
    contents
        .platform_dir()
        .unwrap_or_else(|reason| optin::fail_missing(&reason))
}

fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the audited file is readable");
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn compiler_lib(platform: &Path) -> PathBuf {
    platform.join("openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib")
}

fn count_area(files: &[PathBuf], needle: &str) -> usize {
    files
        .iter()
        .filter(|path| path.to_string_lossy().contains(needle))
        .count()
}

/// The core audit: the installed SDK's ambient surface is bounded, completely
/// observed, and resolves representative real names to the files that declare
/// them.
#[test]
fn the_installed_sdk_publishes_a_complete_bounded_ambient_surface() {
    let Some(contents) = opt_in_root("the real-SDK ambient audit") else {
        return;
    };
    let platform = platform_dir(&contents);
    let sdk = SdkModel::load(&FsLoaderIo, platform.clone());
    assert!(
        sdk.is_available(),
        "the opted-in SDK must index at least one package"
    );
    let discovery = sdk.ambient_index().discovery().clone();
    let files = sdk.ambient_files();
    let names = sdk.ambient_index().names();

    assert!(
        discovery.is_complete(),
        "the installed SDK's ambient surface must be completely observed: {discovery:?}"
    );
    assert_eq!(
        discovery.scanned, discovery.candidates,
        "every candidate was read: {discovery:?}"
    );
    assert_eq!(
        discovery.candidates,
        files.len(),
        "the discovery count is the recorded file list"
    );

    let component = count_area(files, "/component/");
    let global = count_area(files, "/api/global/");
    let compiler = files
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("lib.es") && name.ends_with(".d.ts"))
        })
        .count();
    assert_eq!(
        component + global + compiler,
        files.len(),
        "the three ambient areas account for every recorded file"
    );
    assert!(component > 0 && global > 0 && compiler > 0);

    let version = contents
        .version()
        .unwrap_or_else(|reason| optin::fail_missing(&reason));
    let sdk_pkg = platform.join("sdk-pkg.json");
    let lib = compiler_lib(&platform);
    let ts_version = std::fs::read_to_string(lib.parent().unwrap_or(&lib).join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get("version")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "<unreadable>".to_string());

    eprintln!(
        "real SDK ambient audit: {}={} ({})",
        deveco::ENV_VAR,
        contents.contents().display(),
        contents.shape().name()
    );
    eprintln!(
        "  DevEco version           {} ({:?})",
        version.value, version.source
    );
    eprintln!(
        "  sdk/default              apiVersion={} platform={}",
        sdk_pkg_text(&sdk_pkg, "apiVersion"),
        sdk_pkg_text(&sdk_pkg, "platformVersion")
    );
    eprintln!("  sdk-pkg.json sha256      {}", sha256_file(&sdk_pkg));
    eprintln!("  TypeScript               {ts_version}");
    eprintln!("  SDK identity             {}", sdk.identity());
    eprintln!(
        "  ambient files            {} (component {}, api/global {}, lib.es* {})",
        files.len(),
        component,
        global,
        compiler
    );
    eprintln!("  ambient names            {}", names.len());
    eprintln!(
        "  discovery                candidates={} scanned={} unreadable={} unlistable={} corrupt={} unmodelled={} truncated={} reexport={} declarations={} heritage={} references={}",
        discovery.candidates,
        discovery.scanned,
        discovery.unreadable.len(),
        discovery.unlistable.len(),
        discovery.corrupt.len(),
        discovery.unmodelled_identifiers.len(),
        discovery.truncated,
        discovery.reexport_truncated,
        discovery.declarations_truncated,
        discovery.heritage_truncated,
        discovery.references_truncated
    );

    // Representative real declarations across the three areas. The exact
    // file suffix is asserted because "somewhere under the SDK" would also
    // accept a re-exporting barrel.
    for (name, suffix) in [
        ("Text", "component/text.d.ts"),
        ("Column", "component/column.d.ts"),
        ("Button", "component/button.d.ts"),
        ("Swiper", "component/swiper.d.ts"),
        ("List", "component/list.d.ts"),
        (
            "CustomDialogController",
            "component/custom_dialog_controller.d.ts",
        ),
        ("AppStorage", "component/common_ts_ets_api.d.ts"),
        ("Resource", "api/global/resource.d.ts"),
        ("String", "lib.es"),
        ("String.toString", "lib.es5.d.ts"),
        ("Number.toFixed", "lib.es5.d.ts"),
    ] {
        let (path, _) = sdk
            .ambient_index()
            .get(name)
            .unwrap_or_else(|| panic!("the installed SDK must declare {name}"));
        assert!(
            path.to_string_lossy().contains(suffix),
            "{name} must resolve to {suffix}, got {}",
            path.display()
        );
    }
    assert!(
        sdk.ambient_index().get("String.isWellFormed").is_none(),
        "TypeScript 4.9.5 does not declare String#isWellFormed; the pinned \
         wrapper table correctly keeps it provably absent"
    );
    let global_augmentations: Vec<&PathBuf> = files
        .iter()
        .filter(|path| {
            std::fs::read_to_string(path).is_ok_and(|text| has_global_augmentation(&text))
        })
        .collect();
    assert!(
        global_augmentations.is_empty(),
        "the SDK ambient areas add no project-level `declare global` augmentation: {global_augmentations:?}"
    );

    // The SDK package table, which is a different axis from the ambient
    // surface: the sample project's official diagnosis reports `@kit.ScanKit`
    // as unresolved, while the installed HMS tree declares the kit. The
    // native side resolving it is therefore not an ambient gap.
    for (name, suffix) in [
        ("@kit.ScanKit", "hms/ets/kits/@kit.ScanKit.d.ts"),
        ("@kit.ArkUI", "kits/@kit.ArkUI.d.ts"),
    ] {
        let path = sdk
            .resolve_package(name)
            .unwrap_or_else(|| panic!("the installed SDK must index {name}"));
        assert!(
            path.to_string_lossy().contains(suffix),
            "{name} must resolve to {suffix}, got {}",
            path.display()
        );
    }

    // The compiler baseline the pinned wrapper tables were measured against.
    assert!(
        ts_version.starts_with("4.9.5"),
        "the ambient wrapper baseline is TypeScript 4.9.5; the installed \
         compiler is {ts_version}. Re-measure the pinned member tables before \
         accepting the new surface."
    );
    assert!(
        lib.join("lib.esnext.d.ts").is_file(),
        "the compiler lib the ambient scan records is present"
    );
}

/// `sdk-pkg.json` field as a string, or `<missing>`; diagnostics only.
fn sdk_pkg_text(path: &Path, field: &str) -> String {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get("data")
                .and_then(|data| data.get(field))
                .or_else(|| value.get(field))
                .and_then(|field| field.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "<missing>".to_string())
}

/// The business half: the real project that exposed the cap gap must load
/// with every check target and a complete ambient axis, and no project file's
/// plan may be cut by either bound.
#[test]
fn the_model_suite_ambient_axis_is_complete_on_the_installed_sdk() {
    let Some(contents) = opt_in_root("the real-SDK ambient audit") else {
        return;
    };
    let Some(project_root) = optin::requested(PROJECT_ENV_VAR) else {
        optin::skip(&format!(
            "{PROJECT_ENV_VAR} is not set: the sample-project half of the ambient audit is disabled"
        ));
        return;
    };
    if !project_root.is_dir() {
        optin::fail_missing(&format!(
            "{PROJECT_ENV_VAR}={} is not a directory",
            project_root.display()
        ));
    }
    let platform = platform_dir(&contents);
    let sdk = Arc::new(SdkModel::load(&FsLoaderIo, platform));
    let project = Arc::new(
        ProjectModel::discover_with_error(&project_root).expect("the sample project discovers"),
    );
    let mut host = AnalysisHost::new(project, sdk.clone());
    let load = host.preload_project();

    assert!(
        load.report.failures.is_empty(),
        "the sample project reads cleanly: {:?}",
        load.report.failures
    );
    assert!(
        !load.report.truncated,
        "the project file table is inside its budget"
    );
    assert!(
        !load.report.ambient_incomplete,
        "the ambient axis is complete: {:?}",
        load.report.ambient_unmatched
    );
    assert!(
        load.report.ambient_unmatched.is_empty(),
        "no name is traced as unmatched: {:?}",
        load.report.ambient_unmatched
    );
    assert!(
        host.project_inputs_complete(),
        "the project file table is complete: {:?}",
        host.input_completeness()
    );
    assert!(
        host.sdk_ambient_complete(),
        "the SDK ambient axis is complete: {:?}",
        host.input_completeness()
    );

    let mut truncated = Vec::new();
    let mut incomplete = Vec::new();
    for path in &load.targets {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("target {} unreadable: {error}", path.display()));
        let candidates = ambient_candidate_names(&text, ParseConfig::arkts());
        let plan = SdkBootstrapPlan::from_names(&sdk, candidates.names());
        if candidates.is_truncated() {
            truncated.push(path.clone());
        }
        if !plan.is_complete() {
            incomplete.push(path.clone());
        }
    }
    assert!(
        truncated.is_empty(),
        "no project file is cut by the name cap: {truncated:?}"
    );
    assert!(
        incomplete.is_empty(),
        "no project file is cut by the plan cap: {incomplete:?}"
    );

    eprintln!(
        "real SDK ambient audit (project): targets={} loaded={} published_files={} ambient_incomplete={}",
        load.targets.len(),
        host.input_completeness().loaded,
        load.report.files,
        load.report.ambient_incomplete
    );
}
